#!/usr/bin/env python3
"""Name-addressed sessions (the messaging surface): no starter-terminal identity leaks into panes, list/get/prompt/
read/wait/whoami, blocked sessions are never typed into or restarted, conversation IDs survive
restart and restore, the SessionStart hook records Codex threads, and `session add --task` sends one
first prompt that start and restart never send again. Fake harnesses only.
doors: session-start cli
doors: session-restart cli
doors: session-remove cli
doors: session-stop cli
doors: keys cli
doors: paste cli
"""
import suite_harness
from suite_harness import stop_tmux, Popen, mkdtemp, remains
import argparse, json, os, pathlib, subprocess, tempfile, time, uuid
p = argparse.ArgumentParser(); p.add_argument('--bin', required=True); p.add_argument('--tmux', required=True); p.add_argument('--report', required=True); p.add_argument('--before-bin'); a = p.parse_args()
B = str(pathlib.Path(a.bin).resolve()); T = str(pathlib.Path(a.tmux).resolve())
root = pathlib.Path(mkdtemp(prefix='pctl-sess-', dir=os.path.realpath('/tmp'), tmux=T)); state = root / 's'; home = root / 'home'; results = []
bindir = root / 'bin'; bindir.mkdir()
# Conversation IDs that reach a real launch: unique per run, so two runs on this host cannot hold each other's.
MOVED_ID = 'moved-' + uuid.uuid4().hex
SES_MOVED_ID = 'ses_' + uuid.uuid4().hex
# Codex threads are recorded from a rollout or the hook and then resumed by restart/start/restore: a real UUID
# keeps each run's thread distinct, as real codex requires, and its rollout filename is rollout-<id>.jsonl.
CODEX_THREAD_ID = str(uuid.uuid4())
FALLBACK_THREAD_ID = str(uuid.uuid4())
FAKE = r'''#!/bin/bash
[ "$1" = api ] && { echo "native API unavailable in this fixture" >&2; exit 1; }
echo "$(basename "$0") $*" >> argv.log
env > env.txt
"$PCTL_BIN" --state "$PCTL_STATE" --tmux "$PCTL_TMUX" session whoami > whoami.json 2>&1
echo "> "
while IFS= read -r line; do
  case "$line" in
    __pctl_test_call__\ *) printf '\033[2J\033[H> \n'; python3 "${line#__pctl_test_call__ }"; echo "> " ;;
    work*) echo "✻ Thinking… (3s · esc to interrupt)"; sleep 2; printf '\033[2J\033[Hdone\n> \n' ;;  # real harnesses redraw the footer away
    block*) echo "Do you want to proceed?"; echo "❯ 1. Yes" ;;
    clear*) printf '\033[2J\033[H> \n' ;;
    suggest*) printf '\033[39m❯ \033[2mrun the build and continue\033[0m\n' ;;  # a harness's dim suggested prompt
    later*) sleep 1; echo "the-text-you-wait-for"; echo "> " ;;
    many*) for i in $(seq 1 150); do echo "line-$i"; done; echo "> " ;;
    *) echo "got: $line"; echo "> " ;;
  esac
done
'''
for name in ('claude', 'codex', 'opencode', 'plain'):
    marker = {'claude': '❯', 'codex': '›'}.get(name)
    fake = FAKE if marker is None else FAKE.replace('echo "> "', f"printf '{marker} '").replace("> \\n'", marker + " '")
    (bindir / name).write_text(fake); (bindir / name).chmod(0o755)
# Raw mode: nothing is buffered or echoed, so every byte a key sends shows as its hex value.
# It announces itself first: keys sent before the pane is raw land in the line buffer instead.
RAWKEYS = r'''#!/usr/bin/env python3
import os, sys, tty
tty.setraw(0)
sys.stdout.write('raw-ready\r\n'); sys.stdout.flush()
while True:
    b = os.read(0, 1)
    if not b: break
    sys.stdout.write('%02x|' % b[0]); sys.stdout.flush()
'''
(bindir / 'rawkeys').write_text(RAWKEYS); (bindir / 'rawkeys').chmod(0o755)
# Every line it receives goes to prompts.log, so a prompt typed twice shows as two lines.
PACKET = r'''#!/bin/bash
echo "$(basename "$0") $*" >> argv.log
echo "> "
while IFS= read -r line; do echo "$line" >> prompts.log; echo "got: $line"; echo "> "; done
'''
(bindir / 'packet').write_text(PACKET); (bindir / 'packet').chmod(0o755)
# The caller is a pane of a permission-carrying terminal app (config: [server] start_env) inside a
# Codex command: none of that identity may reach PCTL panes.
(home / '.config' / 'pctl').mkdir(parents=True, exist_ok=True)
(home / '.config' / 'pctl' / 'config.toml').write_text('[server]\nstart_env = "TERMAPP_ENV"\n')
ENV = {k: v for k, v in os.environ.items() if not k.startswith(('PCTL_', 'XDG_CONFIG'))}
ENV.update(PCTL_STARTING_SERVER='1', CODEX_HOME=str(home / '.codex'), HOME=str(home), TERMAPP_ENV='1', TERMAPP_PANE_ID='w9:p9', TERMAPP_SOCKET_PATH='/nonexistent', CODEX_THREAD_ID='leak')
def cli(*args, ok=True, env=None, stdin=None):
    argv = [B, '--state', str(state), '--tmux', T, *map(str, args)]
    q = suite_harness.run_in_session(argv, env or ENV, input=stdin) or subprocess.run(argv, text=True, capture_output=True, timeout=30, env=env or ENV, input=stdin)
    assert (q.returncode == 0) == ok, (args, q.returncode, q.stderr, q.stdout)
    return (json.loads(q.stdout) if q.stdout.strip().startswith(('{', '[')) else q.stdout) if ok else q.stderr
def until(fn, seconds=10):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if fn(): return True
        time.sleep(0.1)
    return fn()
def case(name, fn):
    t = time.monotonic(); fn(); results.append({'test': name, 'passed': True, 'seconds': round(time.monotonic() - t, 3)}); print('PASS', name, flush=True)
def cwd(n):
    d = root / 'proj' / n; d.mkdir(parents=True, exist_ok=True); return d
try:
    def add():
        for n, exe in (('c-main', 'claude'), ('x-work', 'codex'), ('p-shell', 'plain')):
            v = cli('session', 'add', '--name', n, '--cwd', cwd(n), '--project', 'demo', '--', bindir / exe)
            assert v['process'] == 'running' and v['project'] == 'demo', v
        assert 'conflict' in cli('session', 'add', '--name', 'c-main', '--cwd', cwd('c-main'), '--', bindir / 'plain', ok=False)
        names = [s['name'] for s in cli('session', 'list')]
        assert names == ['c-main', 'x-work', 'p-shell'], names
    case('session add registers, opts in and starts; names are unique', add)
    def explain():
        assert until(lambda: '>' in cli('session', 'read', 'p-shell'))
        def output(binary, *args):
            q = subprocess.run([binary, '--state', str(state), '--tmux', T, *args],
                               env=ENV, capture_output=True, check=True)
            return q.stdout
        before_list = output(B, 'session', 'list', '--full')
        before_get = output(B, 'session', 'get', 'p-shell')
        e = cli('session', 'explain', 'p-shell')
        assert e['status'] == 'idle' and e['rule'] == 'idle: no rule matched', e
        assert e['row'] is None and e['text'] is None and e['considered_rows'], e
        assert isinstance(e['pane_title'], str), e
        assert output(B, 'session', 'list', '--full') == before_list
        assert output(B, 'session', 'get', 'p-shell') == before_get
        if a.before_bin:
            assert json.loads(output(str(pathlib.Path(a.before_bin).resolve()), 'session', 'list')) == json.loads(before_list)
            assert json.loads(output(str(pathlib.Path(a.before_bin).resolve()), 'session', 'get', 'p-shell')) == json.loads(before_get)
    case('explain leaves full list/get byte-identical (optional pre-change binary compares JSON values)', explain)
    def no_leak():
        env = cwd('p-shell') / 'env.txt'
        assert until(env.exists)
        text = env.read_text()
        leaked = [l.split('=')[0] for l in text.splitlines() if l.startswith('TERMAPP_') or l.startswith('CODEX_THREAD_ID=') or l.startswith('PCTL_STARTING_SERVER=')]
        assert leaked == [], leaked
        assert 'PCTL_AGENT_ID=' in text
    case('PCTL panes carry no start_env-prefixed variables or CODEX_THREAD_ID from the server starter', no_leak)
    def whoami():
        f = cwd('c-main') / 'whoami.json'
        assert until(lambda: f.exists() and f.read_text().strip())
        v = json.loads(f.read_text()); assert v['name'] == 'c-main' and v['current_run'], v
    case('whoami names the caller from inside its pane', whoami)
    def prompt_read():
        assert until(lambda: cli('session', 'get', 'p-shell')['status'] == 'idle')
        v = cli('session', 'prompt', 'p-shell', 'hello 한글 "q" $HOME')
        assert v['status_before'] == 'idle', v
        assert until(lambda: 'got: hello 한글 "q" $HOME' in cli('session', 'read', 'p-shell', '--lines', '5'))
        cli('session', 'prompt', 'p-shell', 'line one\nline two')
        assert until(lambda: 'got: line two' in cli('session', 'read', 'p-shell', '--lines', '5'))
        assert len(cli('session', 'read', 'p-shell', '--lines', '3').strip().splitlines()) <= 3
        cli('session', 'prompt', 'p-shell', '-', stdin='STDIN-PROMPT-CANARY')
        assert 'STDIN-PROMPT-CANARY' in cli('session', 'read', 'p-shell', '--lines', '30')
    case('prompt delivers text (multi-line too) and read shows the screen tail', prompt_read)
    def working_wait():
        cli('session', 'prompt', 'p-shell', 'work')
        assert until(lambda: cli('session', 'get', 'p-shell')['status'] == 'working', 3)
        assert 'busy' in cli('session', 'restart', 'p-shell', ok=False)
        v = cli('session', 'wait', 'p-shell', '--timeout-ms', '10000')
        assert v['status'] == 'idle', v
        assert 'timeout' in cli('session', 'wait', 'p-shell', '--until', 'working', '--timeout-ms', '600', ok=False)
    case('working is detected, restart waits for it, wait returns when idle', working_wait)
    def blocked():
        cli('session', 'prompt', 'p-shell', 'block')
        assert until(lambda: cli('session', 'get', 'p-shell')['status'] == 'blocked', 3)
        e = cli('session', 'explain', 'p-shell')
        assert e['status'] == 'blocked' and e['row'] > 0 and e['text'], e
        assert 'blocked' in cli('session', 'prompt', 'p-shell', 'yes', ok=False)
        assert 'blocked' in cli('session', 'restart', 'p-shell', '--force', ok=False)
        assert 'got: yes' not in cli('session', 'read', 'p-shell')
        s = cli('session', 'get', 'p-shell')
        cli('input', 'paste', '--agent', s['agent_id'], '--expected-run', s['run_id'], '--text', 'clear')
        cli('input', 'submit', '--agent', s['agent_id'], '--expected-run', s['run_id'])
        assert until(lambda: cli('session', 'get', 'p-shell')['status'] == 'idle')
    case('blocked sessions are reported, never typed into or restarted', blocked)
    def claude_resume():
        c = cli('session', 'get', 'c-main')['conversation']; assert c, 'claude gets a fixed session id'
        log = cwd('c-main') / 'argv.log'
        assert until(lambda: log.exists() and log.read_text().strip()), 'first start logged'
        assert log.read_text().splitlines()[0] == f'claude --name c-main --session-id {c}'
        cli('session', 'restart', 'c-main')
        assert until(lambda: len(log.read_text().splitlines()) == 2)
        assert log.read_text().splitlines()[1] == f'claude --name c-main --resume {c}'
    case('claude: fixed --session-id on first start, --resume on restart', claude_resume)
    def moved():
        cli('session', 'add', '--name', 'c-moved', '--cwd', cwd('c-moved'), '--conversation', MOVED_ID, '--', bindir / 'claude')
        log = cwd('c-moved') / 'argv.log'
        assert until(lambda: log.exists() and log.read_text().strip())
        assert log.read_text().splitlines()[0] == 'claude --name c-moved --resume ' + MOVED_ID
        assert cli('session', 'get', 'c-moved')['conversation'] == MOVED_ID
        assert 'needs a claude, codex or opencode' in cli('session', 'add', '--name', 'p-moved', '--cwd', cwd('p-moved'), '--conversation', 'x', '--', bindir / 'plain', ok=False)
    case('add --conversation starts a moved session in its existing conversation', moved)
    def opencode_resume():
        # The fake is reached by absolute path, never the real binary or its storage.
        cli('session', 'add', '--name', 'o-main', '--cwd', cwd('o-main'), '--', bindir / 'opencode')
        c = cli('session', 'get', 'o-main')['conversation']
        assert c and c.startswith('ses_') and len(c) == 30, c
        log = cwd('o-main') / 'argv.log'
        assert until(lambda: log.exists() and log.read_text().strip())
        assert log.read_text().splitlines()[0] == f'opencode --session {c}'
        cli('session', 'restart', 'o-main')
        assert until(lambda: len(log.read_text().splitlines()) == 2)
        assert log.read_text().splitlines()[1] == f'opencode --session {c}', 'the same session id resumes'
        assert cli('session', 'get', 'o-main')['conversation'] == c
    case('opencode: a picked --session id on the first start, the same one on restart', opencode_resume)
    def opencode_model():
        cli('session', 'add', '--name', 'o-model', '--cwd', cwd('o-model'), '--model', 'opencode/glm-5.3-flash-free', '--', bindir / 'opencode')
        c = cli('session', 'get', 'o-model')['conversation']
        assert c and c.startswith('ses_') and len(c) == 30, c
        log = cwd('o-model') / 'argv.log'
        assert until(lambda: log.exists() and log.read_text().strip())
        assert log.read_text().splitlines()[0] == f'opencode --standalone --session {c}'
        env = cwd('o-model') / 'env.txt'
        assert until(env.exists) and 'OPENCODE_CONFIG_CONTENT={"model":"opencode/glm-5.3-flash-free"}' in env.read_text(), 'the private-server model path still applies'
        cli('session', 'restart', 'o-model')
        assert until(lambda: log.read_text().splitlines()[-1] == f'opencode --standalone --session {c}')
    case('opencode --model: the session id rides along with OPENCODE_CONFIG_CONTENT and --standalone', opencode_model)
    def opencode_moved():
        cli('session', 'add', '--name', 'o-moved', '--cwd', cwd('o-moved'), '--conversation', SES_MOVED_ID, '--', bindir / 'opencode')
        log = cwd('o-moved') / 'argv.log'
        assert until(lambda: log.exists() and log.read_text().strip())
        assert log.read_text().splitlines()[0] == 'opencode --session ' + SES_MOVED_ID
        assert cli('session', 'get', 'o-moved')['conversation'] == SES_MOVED_ID
        assert 'invalid conversation ID' in cli('session', 'add', '--name', 'o-bad', '--cwd', cwd('o-bad'), '--conversation', 'ses_x;rm -rf', '--', bindir / 'opencode', ok=False)
        # A profile that picks its own conversation keeps doing so.
        cli('session', 'add', '--name', 'o-own', '--cwd', cwd('o-own'), '--', bindir / 'opencode', '--continue')
        assert cli('session', 'get', 'o-own')['conversation'] is None, 'no id is recorded for a profile that picks its own'
        log = cwd('o-own') / 'argv.log'
        assert until(lambda: log.exists() and log.read_text().strip())
        assert log.read_text().splitlines()[0] == 'opencode --continue'
    case('opencode: --conversation resumes a known id; a profile that picks its own is untouched', opencode_moved)
    def edit_harness():
        original = cli('session', 'add', '--name', 'edit-harness', '--cwd', cwd('edit-harness'), '--', bindir / 'opencode')
        def stop():
            v = cli('session', 'get', 'edit-harness')
            cli('agent', 'terminate', '--agent', v['agent_id'], '--expected-run', v['run_id'])
        def edit(exe, *args):
            return cli('agent', 'edit', '--agent', original['agent_id'], '--name', 'edit-harness', '--cwd', cwd('edit-harness'), '--', *exe, *args)
        stop()
        same = edit(['env', 'MODEL=fake', bindir / 'opencode'], '--standalone')
        assert same['conversation'] == original['conversation'] and same['conversation_cleared'] is False
        changed = edit([bindir / 'codex'])
        assert changed['conversation'] is None and changed['conversation_cleared'] is True, changed
        v = cli('session', 'start', 'edit-harness', '--new')
        day = home / '.codex/sessions/2026/10/17'; day.mkdir(parents=True, exist_ok=True)
        (day / 'rollout-edit-thread.jsonl').write_text(json.dumps({'type': 'session_meta', 'payload': {'id': 'edit-thread', 'cwd': str(cwd('edit-harness'))}}) + '\n')
        env = dict(ENV, PCTL_AGENT_ID=v['agent_id'], PCTL_RUN_ID=v['run_id'])
        cli('session', 'hook', env=env, stdin='{"session_id":"edit-thread"}')
        assert cli('session', 'get', 'edit-harness')['conversation'] == 'edit-thread'
        stop()
        changed = edit([bindir / 'claude'])
        assert changed['conversation'] is None and changed['conversation_cleared'] is True
        v = cli('session', 'start', 'edit-harness', '--new')
        assert v['conversation'] != original['conversation'] and v['conversation'] != 'edit-thread'
        log = (cwd('edit-harness') / 'argv.log').read_text().splitlines()
        assert log[-1] == 'claude --name edit-harness --session-id ' + v['conversation'], log
        stop(); cli('session', 'remove', 'edit-harness')
    case('agent edit clears OpenCode→Codex and Codex→Claude IDs, reports it, preserves same-harness ID and starts fresh', edit_harness)
    def start_stopped():
        assert 'has_run' in cli('session', 'start', 'c-moved', ok=False)
        s = cli('session', 'get', 'c-moved')
        cli('agent', 'terminate', '--agent', s['agent_id'], '--expected-run', s['run_id'])
        assert cli('session', 'get', 'c-moved')['process'] == 'stopped'
        e = cli('session', 'explain', 'c-moved')
        assert e['status'] == 'stopped' and e['considered_rows'] == [] and e['pane_title'] is None, e
        v = cli('session', 'start', 'c-moved')
        assert v['process'] == 'running' and v['conversation'] == MOVED_ID, v
        log = cwd('c-moved') / 'argv.log'
        assert until(lambda: log.read_text().splitlines()[-1] == 'claude --name c-moved --resume ' + MOVED_ID)
    case('start runs a stopped session in its saved conversation', start_stopped)
    def remove():
        assert 'has_run' in cli('session', 'remove', 'c-moved', ok=False)
        s = cli('session', 'get', 'c-moved')
        cli('agent', 'terminate', '--agent', s['agent_id'], '--expected-run', s['run_id'])
        assert cli('session', 'remove', 'c-moved')['removed'] == 'c-moved'
        assert 'c-moved' not in [x['name'] for x in cli('session', 'list')]
        assert 'not_found' in cli('session', 'remove', 'c-moved', ok=False)
    case('remove unregisters only a session without a run', remove)
    def codex_hook():
        assert cli('session', 'get', 'x-work')['conversation'] is None, 'no rollout: unknown, no guess'
        s = cli('session', 'get', 'x-work')
        day = home / '.codex/sessions/2026/10/15'; day.mkdir(parents=True, exist_ok=True)
        (day / f'rollout-{CODEX_THREAD_ID}.jsonl').write_text(json.dumps({'type': 'session_meta', 'payload': {'id': CODEX_THREAD_ID, 'cwd': str(cwd('x-work'))}}) + '\n')
        # Silent always: Claude adds SessionStart hook output to the conversation.
        assert cli('session', 'hook', stdin='{"session_id":"t-outside"}') == ''
        assert cli('session', 'hook', stdin='not json') == ''
        env = dict(ENV, PCTL_AGENT_ID=s['agent_id'], PCTL_RUN_ID=s['run_id'])
        assert cli('session', 'hook', env=env, stdin=json.dumps({'hook_event_name': 'SessionStart', 'session_id': CODEX_THREAD_ID})) == ''
        stale = dict(env, PCTL_RUN_ID='old')
        cli('session', 'hook', env=stale, stdin='{"session_id":"other"}')
        assert cli('session', 'get', 'x-work')['conversation'] == CODEX_THREAD_ID
        cli('session', 'restart', 'x-work')
        log = cwd('x-work') / 'argv.log'
        assert until(lambda: log.exists() and 'codex resume ' + CODEX_THREAD_ID in log.read_text())
    case('codex: hook records the thread for the current run only; restart resumes it', codex_hook)
    def nested_hook():
        # The harness's own SessionStart hook runs in a shell under it. Then a command it runs
        # (`claude -p ... --no-session-persistence`) starts a second harness that inherits the run's
        # identity and runs the same hook: that id has no transcript and must not be recorded.
        nest = root / 'nest-bin'; nest.mkdir(exist_ok=True)
        (nest / 'claude').write_text(r"""#!/bin/bash
hook() { sh -c 'echo "{\"session_id\":\"$0\"}" | "$PCTL_BIN" --state "$PCTL_STATE" --tmux "$PCTL_TMUX" session hook; "$PCTL_BIN" --state "$PCTL_STATE" --tmux "$PCTL_TMUX" hooks run start < /dev/null > "$0.start"; exit 0' "$1"; }
if [ "$1" = nested ]; then hook nested-conversation; exit 0; fi
hook own-conversation
bash -c '"$0" nested; exit 0' "$0"
touch hooks.done
while true; do sleep 1; done
""")
        (nest / 'claude').chmod(0o755)
        cli('session', 'add', '--name', 'c-nested', '--cwd', cwd('c-nested'), '--', nest / 'claude')
        assert until(lambda: (cwd('c-nested') / 'hooks.done').exists())
        got = cli('session', 'get', 'c-nested')['conversation']
        assert got == 'own-conversation', got
        assert 'pctl:' in (cwd('c-nested') / 'own-conversation.start').read_text(), 'the session gets its notes pointer'
        assert (cwd('c-nested') / 'nested-conversation.start').read_text() == '', 'the child gets no session nudge'
        s = cli('session', 'get', 'c-nested')
        cli('agent', 'terminate', '--agent', s['agent_id'], '--expected-run', s['run_id'])
        cli('session', 'remove', 'c-nested')
    case('claude: a harness started inside the session does not replace its conversation or get its nudges', nested_hook)
    def codex_fallback():
        cli('session', 'add', '--name', 'x-two', '--cwd', cwd('x-two'), '--', bindir / 'codex')
        day = home / '.codex/sessions/2026/10/15'; day.mkdir(parents=True, exist_ok=True)
        os.utime(home / '.codex/sessions', (0, 0)); os.utime(home / '.codex/sessions/2026', (0, 0))  # old year folders, as on a real host
        meta = lambda i: json.dumps({'type': 'session_meta', 'payload': {'id': i, 'cwd': str(cwd('x-two'))}}) + '\n'
        (day / f'rollout-{FALLBACK_THREAD_ID}.jsonl').write_text(meta(FALLBACK_THREAD_ID))
        assert cli('session', 'get', 'x-two')['conversation'] == FALLBACK_THREAD_ID
        audit = [json.loads(line) for line in (state / 'audit.jsonl').read_text().splitlines()]
        proof = next(json.loads(row['result']) for row in reversed(audit) if row['action'] == 'codex_conversation' and FALLBACK_THREAD_ID in row['result'])
        assert proof['created_at'] >= proof['run_started_at'] and proof['creation_precision'] == 'seconds' and proof['creation_source'], proof
        cli('session', 'add', '--name', 'x-three', '--cwd', cwd('x-three'), '--', bindir / 'codex')
        meta3 = lambda i: json.dumps({'type': 'session_meta', 'payload': {'id': i, 'cwd': str(cwd('x-three'))}}) + '\n'
        (day / 'rollout-twin-a.jsonl').write_text(meta3('twin-a')); (day / 'rollout-twin-b.jsonl').write_text(meta3('twin-b'))
        assert cli('session', 'get', 'x-three')['conversation'] is None, 'two candidates: unknown'
    case('codex fallback: one rollout candidate is taken, two are left unknown', codex_fallback)
    def unknown_conversation():
        log3 = cwd('x-three') / 'argv.log'; assert until(log3.exists)
        assert 'conversation_unknown' in cli('session', 'restart', 'x-three', ok=False)
        assert len((cwd('x-three') / 'argv.log').read_text().splitlines()) == 1, 'not restarted'
    case('restart refuses a session whose conversation ID is unknown', unknown_conversation)
    def gate():
        outside = {k: v for k, v in ENV.items() if not k.startswith('TERMAPP_') and k != 'PCTL_STARTING_SERVER'}
        bare = root / 'bare-home'; bare.mkdir(exist_ok=True)
        denied = subprocess.run([B, '--state', str(root / 'denied'), '--tmux', T, 'session', 'add', '--name', 'g', '--cwd', str(cwd('g')), '--', str(bindir / 'plain')], text=True, capture_output=True, timeout=30, env=outside)
        assert denied.returncode != 0 and 'start_command' in denied.stderr, denied.stderr
        for i, env in enumerate((dict(outside, HOME=str(bare)), ENV)):
            other = root / f'start-{i}'
            try:
                q = subprocess.run([B, '--state', str(other), '--tmux', T, 'session', 'add', '--name', 'g', '--cwd', str(cwd('g')), '--', str(bindir / 'plain')], text=True, capture_output=True, timeout=30, env=env)
                assert q.returncode == 0, (q.stdout, q.stderr)
                assert subprocess.run([T, '-S', str(other / 'tmux.sock'), 'ls'], capture_output=True).returncode == 0
            finally:
                stop_tmux(T, str(other / 'tmux.sock'), capture_output=True)
        stop_tmux(T, str(state / 'tmux.sock'), capture_output=True)
        assert all(s['process'] == 'lost' for s in cli('session', 'list', env=outside))
        e = cli('session', 'explain', 'p-shell')
        assert e['status'] == 'lost' and e['row'] is None, e
    case('unconfigured terminals and marked carriers start directly; outside configured carriers require start_command', gate)
    def restore():
        before = {s['name']: s['conversation'] for s in cli('session', 'list')}
        out = {o['name']: o for o in cli('session', 'restore')['restored']}
        assert sorted(out) == sorted(before), out
        assert 'conversation_unknown' in out['x-three']['error'], out['x-three']
        assert all(o['error'] is None for n, o in out.items() if n != 'x-three'), out
        after = {s['name']: s for s in cli('session', 'list')}
        assert after['x-three']['process'] == 'lost', 'skipped session stays visible as lost'
        assert all(s['process'] == 'running' for n, s in after.items() if n != 'x-three'), after
        assert {n: s['conversation'] for n, s in after.items()} == before
        log = cwd('c-main') / 'argv.log'
        assert until(lambda: log.read_text().splitlines()[-1] == f"claude --name c-main --resume {before['c-main']}")
        assert until(lambda: (cwd('x-work') / 'argv.log').read_text().splitlines()[-1].startswith('codex resume ' + CODEX_THREAD_ID + ' -c '))
        assert 'conversation_unknown' in cli('session', 'restore')['restored'][0]['error'], 'live runs are left alone'
        fresh = cli('session', 'restore', '--new')['restored']
        assert [o['name'] for o in fresh] == ['x-three'] and fresh[0]['error'] is None, fresh
        assert cli('session', 'get', 'x-three')['process'] == 'running'
        assert cli('session', 'restore')['restored'] == []
    case('restore resumes lost sessions, skips unknown conversations unless --new', restore)
    def hup_ready(name):
        # A registered process can run before its shell installs the hangup trap.
        assert until(lambda: 'HUP-READY' in cli('session', 'read', name, '--lines', '10')), 'hangup trap ready'
    def lost_one_recovers():
        # Replay C4 (lost-run): only this session's pane is gone (the others keep the server up); its
        # run record stays. restart, and start, run it again in its saved conversation.
        sock = str(state / 'tmux.sock')
        for name, verb, resume in (('c-main', 'restart', 'claude --name c-main --resume '), ('x-work', 'start', 'codex resume ' + CODEX_THREAD_ID)):
            s = cli('session', 'get', name); conv = s['conversation']
            subprocess.run([T, '-S', sock, 'kill-pane', '-t', s['pane']], check=True)
            assert until(lambda: cli('session', 'get', name)['status'] == 'lost'), cli('session', 'get', name)
            assert cli('session', 'get', 'p-shell')['process'] == 'running', 'the anchor keeps running'
            v = cli('session', verb, name)
            assert v['run_id'] and v['run_id'] != s['run_id'] and v['conversation'] == conv, (verb, v)
            assert until(lambda: cli('session', 'get', name)['process'] == 'running'), cli('session', 'get', name)
            log = cwd(name) / 'argv.log'
            assert until(lambda: log.read_text().splitlines()[-1].startswith(resume)), log.read_text()
        # A live session is still refused a second start.
        assert 'has_run' in cli('session', 'start', 'c-main', ok=False)
        # A program that outlives its pane (it ignores the hangup): no second one is started beside it.
        keep = bindir / 'hupkeep'; keep.write_text('#!/bin/bash\ntrap "" HUP\necho HUP-READY\necho "> "\nwhile true; do sleep 0.2; done\n'); keep.chmod(0o755)
        cli('session', 'add', '--name', 'h-keep', '--cwd', cwd('h-keep'), '--', keep)
        assert until(lambda: cli('session', 'get', 'h-keep')['process'] == 'running')
        hup_ready('h-keep')
        subprocess.run([T, '-S', sock, 'kill-pane', '-t', cli('session', 'get', 'h-keep')['pane']], check=True)
        assert until(lambda: cli('session', 'get', 'h-keep')['status'] == 'lost')
        survivor = subprocess.run(['pgrep', '-f', str(keep)], text=True, capture_output=True).stdout.split()
        assert survivor, 'the program outlived its pane'
        assert 'old_process_survived' in cli('session', 'restart', 'h-keep', ok=False)
        assert cli('session', 'get', 'h-keep')['status'] == 'lost', 'nothing was started'
        subprocess.run(['kill', *survivor])
        assert until(lambda: not subprocess.run(['pgrep', '-f', str(keep)], capture_output=True).stdout)
        assert cli('session', 'restart', 'h-keep')['process'] == 'running', 'once it is gone the session runs again'
        h = cli('session', 'get', 'h-keep'); cli('agent', 'terminate', '--agent', h['agent_id'], '--expected-run', h['run_id'])
        subprocess.run(['pkill', '-f', str(keep)])  # it outlives its pane
    case('a lost session (pane gone, run kept) is run again by restart or start in its saved conversation, but not while its program outlives the pane', lost_one_recovers)
    def restore_leaves_a_survivor():
        # A lost session whose program outlives its pane (it ignores the hangup): restore starts no second
        # one beside it, says why, and keeps it lost; once the program is gone, restore runs it again.
        sock = str(state / 'tmux.sock')
        keep = bindir / 'hupkeep2'; keep.write_text('#!/bin/bash\ntrap "" HUP\necho HUP-READY\necho "> "\nwhile true; do sleep 0.2; done\n'); keep.chmod(0o755)
        survivors = lambda: subprocess.run(['pgrep', '-f', str(keep)], text=True, capture_output=True).stdout.split()
        cli('session', 'add', '--name', 'h-keep2', '--cwd', cwd('h-keep2'), '--', keep)
        assert until(lambda: cli('session', 'get', 'h-keep2')['process'] == 'running')
        hup_ready('h-keep2')
        subprocess.run([T, '-S', sock, 'kill-pane', '-t', cli('session', 'get', 'h-keep2')['pane']], check=True)
        assert until(lambda: cli('session', 'get', 'h-keep2')['status'] == 'lost')
        assert len(survivors()) == 1, 'the program outlived its pane'
        out = cli('session', 'restore')['restored']
        assert [o['name'] for o in out] == ['h-keep2'] and 'old_process_survived' in (out[0]['error'] or ''), out
        assert cli('session', 'get', 'h-keep2')['status'] == 'lost' and len(survivors()) == 1, 'nothing was started beside it'
        subprocess.run(['kill', *survivors()])
        assert until(lambda: not survivors())
        out = cli('session', 'restore')['restored']
        assert [o['name'] for o in out] == ['h-keep2'] and out[0]['error'] is None, out
        assert cli('session', 'get', 'h-keep2')['process'] == 'running'
        h = cli('session', 'get', 'h-keep2'); cli('agent', 'terminate', '--agent', h['agent_id'], '--expected-run', h['run_id'])
        subprocess.run(['pkill', '-f', str(keep)])  # it outlives its pane
    case('restore starts no second program beside one that outlived its pane, and says so; once it is gone it restores', restore_leaves_a_survivor)
    def restore_keeps_the_survivor_recorded():
        # While restore starts other lost sessions (each takes its 500 ms settle), the survivor's run stays
        # recorded: a start of it in that time is refused, and no second program runs on its conversation.
        sock = str(state / 'tmux.sock')
        keep = bindir / 'hupkeep3'; keep.write_text('#!/bin/bash\ntrap "" HUP\necho HUP-READY\necho "> "\nwhile true; do sleep 0.2; done\n'); keep.chmod(0o755)
        survivors = lambda: subprocess.run(['pgrep', '-f', str(keep)], text=True, capture_output=True).stdout.split()
        cli('session', 'add', '--name', 'h-keep3', '--cwd', cwd('h-keep3'), '--', keep)
        for n in ('l-a', 'l-b', 'l-c'): cli('session', 'add', '--name', n, '--cwd', cwd(n), '--', bindir / 'plain')
        assert until(lambda: all(cli('session', 'get', n)['process'] == 'running' for n in ('h-keep3', 'l-a', 'l-b', 'l-c')))
        hup_ready('h-keep3')
        old = {n: cli('session', 'get', n)['run_id'] for n in ('l-a', 'l-b', 'l-c')}
        for n in ('h-keep3', 'l-a', 'l-b', 'l-c'):
            subprocess.run([T, '-S', sock, 'kill-pane', '-t', cli('session', 'get', n)['pane']], check=True)
        assert until(lambda: all(cli('session', 'get', n)['status'] == 'lost' for n in ('h-keep3', 'l-a', 'l-b', 'l-c')))
        assert len(survivors()) == 1
        restore = Popen([B, '--state', str(state), '--tmux', T, 'session', 'restore'], text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=ENV)
        assert until(lambda: any(cli('session', 'get', n)['run_id'] not in ('', None, old[n]) for n in old), 15), 'restore started another session'
        start = subprocess.run([B, '--state', str(state), '--tmux', T, 'session', 'start', 'h-keep3'], text=True, capture_output=True, timeout=30, env=ENV)
        restore.communicate(timeout=60)
        assert start.returncode != 0 and 'old_process_survived' in start.stderr, ('a start during restore', start.stdout, start.stderr)
        assert len(survivors()) == 1, 'a second program runs on its conversation'
        runs = [x for x in json.loads((state / 'registry.json').read_text())['runs'] if x['agent_id'] == cli('session', 'get', 'h-keep3')['agent_id']]
        assert len(runs) == 1, runs
        assert all(cli('session', 'get', n)['process'] == 'running' for n in old)
        subprocess.run(['pkill', '-f', str(keep)]); assert until(lambda: not survivors())
        # Leave it stopped with nothing running: start it (its program is gone now), stop it, end its program.
        cli('session', 'start', 'h-keep3'); h = cli('session', 'get', 'h-keep3')
        cli('agent', 'terminate', '--agent', h['agent_id'], '--expected-run', h['run_id'])
        subprocess.run(['pkill', '-f', str(keep)])  # it outlives its pane
    case('while restore starts other lost sessions the survivor stays recorded: a start of it then is refused, one program', restore_keeps_the_survivor_recorded)
    def restore_without_server_and_a_survivor():
        # The server is gone but one program still runs: a new server needs a registry with no runs, and the
        # survivor's run must stay; restore refuses and changes nothing until the program has ended.
        keep = bindir / 'hupkeep4'; keep.write_text('#!/bin/bash\ntrap "" HUP\necho HUP-READY\necho "> "\nwhile true; do sleep 0.2; done\n'); keep.chmod(0o755)
        survivors = lambda: subprocess.run(['pgrep', '-f', str(keep)], text=True, capture_output=True).stdout.split()
        try:
            cli('session', 'add', '--name', 'h-keep4', '--cwd', cwd('h-keep4'), '--', keep)
            assert until(lambda: cli('session', 'get', 'h-keep4')['process'] == 'running')
            hup_ready('h-keep4')
            # The refusal fixture needs the old program alive after its server stops.
            server_only = [T, '-S', str(state / 'tmux.sock'), 'kill-server']
            subprocess.run(server_only, capture_output=True, check=True, timeout=10)
            assert until(lambda: len(survivors()) == 1 and cli('session', 'get', 'h-keep4')['status'] == 'lost')
            before = json.loads((state / 'registry.json').read_text())['runs']
            err = cli('session', 'restore', ok=False)
            assert 'old_process_survived' in err and 'h-keep4' in err, err
            assert json.loads((state / 'registry.json').read_text())['runs'] == before, 'a refused restore changes nothing'
            subprocess.run(['pkill', '-f', str(keep)]); assert until(lambda: not survivors())
            out = cli('session', 'restore')['restored']
            assert any(o['name'] == 'h-keep4' and o['error'] is None for o in out), out
            h = cli('session', 'get', 'h-keep4'); cli('agent', 'terminate', '--agent', h['agent_id'], '--expected-run', h['run_id'])
        finally:
            subprocess.run(['pkill', '-f', str(keep)])
            assert until(lambda: not survivors()), 'the fixture ends its own survivor'
    case('with the server gone and a program still running, restore refuses and changes nothing; once it ends, restore runs', restore_without_server_and_a_survivor)
    def keys_reach_pane():
        cli('session', 'add', '--name', 'k-raw', '--cwd', cwd('k-raw'), '--project', 'demo', '--', bindir / 'rawkeys')
        assert until(lambda: 'raw-ready' in cli('session', 'read', 'k-raw', '--lines', '3')), 'the pane is raw before any key'
        v = cli('session', 'keys', 'k-raw', 'Escape', 'Up', '5')
        assert v['name'] == 'k-raw' and v['keys'] == ['Escape', 'Up', '5'] and v['was_blocked'] is False, v
        assert until(lambda: '35|' in cli('session', 'read', 'k-raw', '--lines', '3')), cli('session', 'read', 'k-raw', '--lines', '3')
        raw = cli('session', 'read', 'k-raw', '--lines', '3')
        arrow = '1b|4f|41|' if '1b|4f|41|' in raw else '1b|5b|41|'  # Up: application or normal cursor mode
        assert raw.strip().endswith('1b|' + arrow + '35|'), raw  # Escape, Up and the digit 5, in order, as their own bytes
    case('session keys presses Escape, Up and a digit: the bytes arrive in the pane', keys_reach_pane)
    def keys_refused():
        def err(*args):
            return json.loads(cli('session', 'keys', *args, ok=False))['error']
        before = cli('session', 'read', 'k-raw', '--lines', '3')
        for bad in ('F5', 'hello', 'esc', 'ctrl-c', ''):
            assert err('k-raw', bad).startswith('unsupported key'), err('k-raw', bad)
        assert 'unsupported key' in err('k-raw', 'Escape', 'F5'), 'one bad name refuses the whole call'
        assert 'at most 32 keys' in err('k-raw', *['Escape'] * 33)
        assert 'required arguments were not provided' in cli('session', 'keys', 'k-raw', ok=False), 'a call needs at least one key'
        assert cli('session', 'read', 'k-raw', '--lines', '3') == before, 'nothing was sent'
    case('an unknown key name is refused and nothing is sent; at most 32 keys', keys_refused)
    def keys_never_send_a_suggestion():
        cli('session', 'add', '--name', 'c-sug', '--cwd', cwd('c-sug'), '--project', 'demo', '--', bindir / 'claude')
        assert until(lambda: '❯ ' in cli('session', 'read', 'c-sug', '--lines', '3'))
        cli('session', 'prompt', 'c-sug', 'suggest')
        assert until(lambda: 'not typed: run the build and continue' in cli('session', 'read', 'c-sug', '--lines', '3')), cli('session', 'read', 'c-sug', '--lines', '3')
        assert cli('session', 'get', 'c-sug')['draft'] is False, 'a dim suggestion is no draft'
        err = json.loads(cli('session', 'keys', 'c-sug', 'Enter', ok=False))['error']
        assert err.startswith('suggestion_only'), err
        assert cli('session', 'keys', 'c-sug', 'Escape')['keys'] == ['Escape'], 'other keys still go'
        # This shell fixture prints the suggestion; reset its line buffer directly rather than
        # pretending it implements a native editable suggested-prompt composer.
        pane = cli('session', 'get', 'c-sug')['pane']
        subprocess.run([T, '-S', str(state / 'tmux.sock'), 'send-keys', '-t', pane, 'C-u', 'clear', 'Enter'], check=True)
        assert until(lambda: 'not typed' not in cli('session', 'read', 'c-sug', '--lines', '3'))
        assert cli('session', 'keys', 'c-sug', 'Enter')['keys'] == ['Enter'], 'Enter goes once the suggestion is gone'
    case('read labels a harness suggestion as not typed, and keys refuse an Enter that would send it', keys_never_send_a_suggestion)
    def keys_stale_run():
        s = cli('session', 'get', 'k-raw')
        sock = str(state / 'tmux.sock')
        cap = lambda: subprocess.run([T, '-S', sock, 'capture-pane', '-p', '-t', s['pane']], text=True, capture_output=True).stdout
        subprocess.run([T, '-S', sock, 'set-option', '-p', '-t', s['pane'], '@pctl_run', 'someone-else'], check=True)
        before = cap()
        e = json.loads(cli('session', 'keys', 'k-raw', 'Escape', ok=False))['error']
        assert 'controls locked' in e, e
        assert cap() == before, 'a key never lands in a pane whose run changed'
        subprocess.run([T, '-S', sock, 'set-option', '-p', '-t', s['pane'], '@pctl_run', s['run_id']], check=True)
        cli('session', 'keys', 'k-raw', 'n')
        assert until(lambda: '6e|' in cli('session', 'read', 'k-raw', '--lines', '3'))
    case('a pane whose run changed refuses keys; they work again once the run matches', keys_stale_run)
    def keys_blocked():
        cli('session', 'prompt', 'p-shell', 'block')
        assert until(lambda: cli('session', 'get', 'p-shell')['status'] == 'blocked', 3)
        v = cli('session', 'keys', 'p-shell', 'Down', 'Enter')
        assert v['was_blocked'] is True and v['status_before'] == 'blocked', v
        assert until(lambda: 'got:' in cli('session', 'read', 'p-shell', '--lines', '6')), 'the blocked pane read a line'
        e = json.loads(cli('session', 'prompt', 'p-shell', 'yes', ok=False))['error']
        assert e.startswith('blocked:'), e
        assert 'got: yes' not in cli('session', 'read', 'p-shell', '--lines', '6'), 'pasted text is still never an answer'
        s = cli('session', 'get', 'p-shell')
        cli('input', 'paste', '--agent', s['agent_id'], '--expected-run', s['run_id'], '--text', 'clear')
        cli('input', 'submit', '--agent', s['agent_id'], '--expected-run', s['run_id'])
        assert until(lambda: cli('session', 'get', 'p-shell')['status'] == 'idle')
    case('session keys answers a blocked session (was_blocked); session prompt still refuses it', keys_blocked)
    def wait_match():
        cli('session', 'prompt', 'p-shell', 'later')
        v = cli('session', 'wait', 'p-shell', '--match', 'the-text-you-wait-for', '--timeout-ms', '15000')
        assert v['matched'] == 'the-text-you-wait-for' and v['name'] == 'p-shell', v
        cli('session', 'prompt', 'p-shell', 'many')
        assert until(lambda: cli('session', 'get', 'p-shell')['status'] == 'idle', 5)
        vis = subprocess.run([T, '-S', str(state / 'tmux.sock'), 'capture-pane', '-p', '-t', cli('session', 'get', 'p-shell')['pane']], text=True, capture_output=True).stdout
        assert 'line-5' not in vis, 'line-5 is above the visible screen: only the scrollback can match it'
        v = cli('session', 'wait', 'p-shell', '--match', 'line-5\nline-6', '--timeout-ms', '15000')
        assert v['matched'] == 'line-5\nline-6', v
    case('wait --match returns when the text arrives, from the screen or the scrollback', wait_match)
    def wait_match_errors():
        e = json.loads(cli('session', 'wait', 'p-shell', '--match', 'never-shown-xyz', '--timeout-ms', '600', ok=False))['error']
        assert e.startswith('timeout:') and 'never-shown-xyz' in e, e
        e = cli('session', 'wait', 'p-shell', '--match', 'x', '--until', 'idle', '--timeout-ms', '600', ok=False)
        assert 'cannot be used with' in e, e
    case('wait --match times out with timeout:; --match with --until is a usage error', wait_match_errors)
    def packet_refused():
        d = cwd('t-refused'); (d / 'task.md').write_text('t\n')
        before = json.loads((state / 'registry.json').read_text())
        for args in (('--task', 'missing.md'), ('--task', 'task.md', '--read', 'gone.md'), ('--task', '.')):
            e = cli('session', 'add', '--name', 't-refused', '--cwd', d, '--project', 'refused-proj', *args, '--', bindir / 'packet', ok=False)
            assert 'does not exist' in e or 'is not a file' in e, e
        assert 'required' in cli('session', 'add', '--name', 't-refused', '--cwd', d, '--read', 'task.md', '--', bindir / 'packet', ok=False), '--read needs --task'
        assert json.loads((state / 'registry.json').read_text()) == before, 'a refused add leaves no session, project or change behind'
        assert not (d / 'argv.log').exists(), 'nothing was started'
    case('add --task refuses a missing task or document before anything is created', packet_refused)
    def packet_once():
        d = cwd('t-packet'); (d / 'docs').mkdir(exist_ok=True)
        for f in ('task.md', 'docs/a.md', 'b.md'): (d / f).write_text(f + '\n')
        v = cli('session', 'add', '--name', 't-packet', '--cwd', d, '--task', 'task.md', '--read', 'docs/a.md', '--read', d / 'b.md', '--', bindir / 'packet')
        assert v['process'] == 'running' and v['first_prompt']['result'].startswith(('delivered', 'queued')), v
        want = (f"Task: {d / 'task.md'}. Read first: {d / 'docs' / 'a.md'}, {d / 'b.md'}. "
                f"Project notes: {d / 'AGENTS.docs' / 'notes.md'}. Recall first: pctl recall <words>. "
                'Note results and decisions: pctl note "<line>" --kind result. Then do the task.')
        log = d / 'prompts.log'
        assert until(lambda: log.exists() and log.read_text().strip()), 'the first prompt arrives'
        assert log.read_text().splitlines() == [want], log.read_text()
        g = cli('session', 'get', 't-packet')
        assert g['task'] == str(d / 'task.md') and g['read'] == [str(d / 'docs' / 'a.md'), str(d / 'b.md')], g
        stored = next(x for x in json.loads((state / 'registry.json').read_text())['agents'] if x['name'] == 't-packet')
        assert stored['task'] == g['task'] and stored['read'] == g['read'], stored
        plain = next(x for x in json.loads((state / 'registry.json').read_text())['agents'] if x['name'] == 'p-shell')
        assert 'task' not in plain and 'read' not in plain, 'absent when there is no packet'
        assert cli('session', 'get', 'p-shell')['task'] is None and cli('session', 'get', 'p-shell')['read'] == []
        # The fake has no conversation ID, so restart and start need --new.
        cli('session', 'restart', 't-packet', '--new')
        alog = d / 'argv.log'
        assert until(lambda: len(alog.read_text().splitlines()) == 2), 'restarted'
        g = cli('session', 'get', 't-packet')
        cli('agent', 'terminate', '--agent', g['agent_id'], '--expected-run', g['run_id'])
        cli('session', 'start', 't-packet', '--new')
        assert until(lambda: len(alog.read_text().splitlines()) == 3), 'started again'
        assert until(lambda: cli('session', 'get', 't-packet')['status'] == 'idle')
        remains(lambda: log.read_text().splitlines() == [want], 1.5, 'restart and start never resend the first task')
        assert log.read_text().splitlines() == [want], 'restart and start never send it again'
        assert cli('session', 'get', 't-packet')['task'] == str(d / 'task.md'), 'the record keeps it'
    case('add --task sends one first prompt with the exact text; get shows task/read; restart and start do not resend', packet_once)
    def literal_shell_question():
        cli('session', 'add', '--name', 'p-question', '--cwd', cwd('p-question'), '--project', 'demo', '--', bindir / 'plain')
        text = 'Do you want to proceed? (y/n)'
        v = cli('session', 'prompt', 'p-question', text)
        assert v['result'].startswith('delivered'), v
        assert until(lambda: 'got: ' + text in cli('session', 'read', 'p-question')), 'literal shell input was not submitted'
    case('a generic shell accepts literal question words without applying native composer checks', literal_shell_question)
    pathlib.Path(a.report).write_text(json.dumps({'results': results, 'passed': len(results)}, indent=1))
finally:
    stop_tmux(T, str(state / 'tmux.sock'), capture_output=True)
