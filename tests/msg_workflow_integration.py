#!/usr/bin/env python3
"""Verify removed mailbox CLI and compatibility with private legacy state."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import time
import suite_harness

parser = argparse.ArgumentParser()
parser.add_argument('--bin', required=True)
parser.add_argument('--tmux', required=True)
parser.add_argument('--report', required=True)
args = parser.parse_args()
binary = str(Path(args.bin).resolve())
tmux = str(Path(args.tmux).resolve())
root = Path(suite_harness.mkdtemp(prefix='pctl-nomail-', dir=os.path.realpath('/tmp'), tmux=tmux))
state = root / 's'
env = {k: v for k, v in os.environ.items() if not k.startswith('PCTL_')}
env['PCTL_STANDALONE'] = '1'
results = []

def run(*arguments):
    return subprocess.run([binary, '--state', str(state), '--tmux', tmux, *map(str, arguments)],
                          env=env, capture_output=True, text=True, timeout=30)

def cli(*arguments):
    result = run(*arguments)
    assert result.returncode == 0, (arguments, result.stdout, result.stderr)
    return json.loads(result.stdout)

def case(name, function):
    started = time.monotonic()
    function()
    results.append({'test': name, 'passed': True, 'seconds': round(time.monotonic()-started, 4)})
    print('PASS', name, flush=True)

try:
    def messaging_help():
        help_text = run('--help').stdout
        assert any(line.strip().startswith('msg ') for line in help_text.splitlines())
        assert not any(line.strip().startswith('tell ') for line in help_text.splitlines())
        assert 'Usage: msg ' in run('msg', '--help').stdout
        assert not state.exists()
    case('messaging help names the single command without creating state', messaging_help)

    project = cli('project', 'add', '--name', 'fixture', '--root', root)
    def session():
        result = cli('session', 'add', '--project', project['id'], '--name', 'worker', '--cwd', root,
                     '--', *suite_harness.session_fixture('/bin/sleep', '300'))
        agent = cli('agent', 'inspect', '--agent', result['agent_id'])['agent']
        assert agent['input_mode'] == 'terminal-line'
        assert 'collaboration_mode' not in agent
        assert not list(state.glob('mailbox-*.json'))
    case('session add makes no mailbox configuration or store', session)

    def legacy():
        registry = state / 'registry.json'
        data = json.loads(registry.read_text())
        data['agents'][0]['collaboration_mode'] = 'mailbox'
        registry.write_text(json.dumps(data))
        mailbox = state / ('mailbox-' + project['id'] + '.json')
        old = b'legacy mailbox bytes preserved even if invalid'
        mailbox.write_bytes(old)
        assert cli('agent', 'list')['agents']
        assert mailbox.read_bytes() == old
    case('legacy configuration and mailbox files load without reading or deleting the file', legacy)
    Path(args.report).parent.mkdir(parents=True, exist_ok=True)
    Path(args.report).write_text(json.dumps({'passed': True, 'tests': results}, indent=2) + '\n')
finally:
    suite_harness.stop_tmux(tmux, str(state / 'tmux.sock'), capture_output=True)
