#!/usr/bin/env python3
"""Explicit published-ZIP probe with registered synthetic processes, no model or repo helpers.

Run under the reserved VM's exclusive lock and heavy:
python3 tests/distribution_msg_probe.py --zip /path/package.zip --tmux /path/tmux --root /tmp/pctl-zip-probe
Add --session-add-only for one recommended-route round trip. The root must not exist.
Owned profiles/server are stopped; the root retains commands, receipts and cleanup evidence.
This artifact probe is intentionally excluded from ordinary *_integration.py gate discovery.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import select
import shutil
import stat
import subprocess
import sys
import time
import traceback
import uuid
import zipfile


def package_root(archive):
    roots = set()
    for entry in archive.infolist():
        parts = entry.filename.rstrip('/').split('/')
        mode = entry.external_attr >> 16
        if (any(part in ('', '.', '..') for part in parts) or '\\' in entry.filename or
                stat.S_IFMT(mode) not in (0, stat.S_IFREG, stat.S_IFDIR) or
                (len(parts) == 1 and not entry.is_dir())):
            raise ValueError('package must contain ordinary paths below one directory')
        roots.add(parts[0])
    if len(roots) != 1:
        raise ValueError('package must have exactly one root directory')
    name = roots.pop()
    required = {'bin/pctl', 'install.sh', 'SKILL.md', 'BUILDINFO.txt', 'SHA256SUMS'}
    if not {name + '/' + path for path in required}.issubset(archive.namelist()):
        raise ValueError('package is missing required distribution files')
    return name


def write(path, value):
    path.write_text(json.dumps(value, indent=2) + '\n')


def fixture(folder):
    """A registered process receives terminal lines and runs requests as its own children."""
    folder = Path(folder)
    write(folder / 'identity.json', {'pid': os.getpid(), 'ppid': os.getppid(),
          'context': {k: v for k, v in os.environ.items() if k.startswith('PCTL_')},
          'home': os.environ['HOME'], 'path': os.environ['PATH']})
    print('> ', flush=True)
    while True:
        for request in sorted(folder.glob('request-*.json')):
            argv = json.loads(request.read_text())
            child = subprocess.run(argv, text=True, capture_output=True, timeout=45)
            write(request.with_name(request.name.replace('request-', 'response-')),
                  {'argv': argv, 'parent': os.getpid(),
                   'exit': child.returncode, 'stdout': child.stdout, 'stderr': child.stderr})
            request.unlink()
        if select.select([sys.stdin], [], [], .05)[0]:
            line = sys.stdin.readline()
            if not line:
                return
            with (folder / 'received.jsonl').open('a') as stream:
                stream.write(json.dumps(line.rstrip('\r\n')) + '\n')
            print('received: ' + line.strip() + '\n> ', flush=True)


def wait(read, message, seconds=30):
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        value = read()
        if value:
            return value
        time.sleep(.05)
    raise AssertionError(message)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--zip', required=True)
    parser.add_argument('--tmux', required=True)
    parser.add_argument('--root', required=True, help='new short private evidence directory')
    parser.add_argument('--session-add-only', action='store_true',
                        help='one cross-project round trip using the recommended session add route')
    args = parser.parse_args()
    root = Path(args.root).resolve()
    root.mkdir(exist_ok=False)
    home, state, config, system = [root / name for name in ('home', 'state', 'config', 'system')]
    for folder in (home, config, system):
        folder.mkdir()
    tmux = Path(args.tmux).resolve()
    (system / 'tmux').symlink_to(tmux)
    env = {'HOME': str(home), 'XDG_CONFIG_HOME': str(config),
           'XDG_DATA_HOME': str(root / 'data'), 'XDG_STATE_HOME': str(root / 'xdg-state'),
           'PATH': f'{home}/.local/bin:{system}:/usr/bin:/bin', 'SHELL': '/bin/bash',
           'TERM': 'xterm-256color', 'LANG': 'C.UTF-8', 'PCTL_STANDALONE': '1',
           'PCTL_STATE': str(state), 'PCTL_TMUX': str(tmux)}
    results = {'synthetic': True, 'model_calls': 0, 'root': str(root), 'env': env,
               'zip_sha256': hashlib.sha256(Path(args.zip).read_bytes()).hexdigest(),
               'commands': [], 'checks': [], 'cleanup': {}}
    started = []

    def run(argv, ok=True):
        q = subprocess.run(list(map(str, argv)), cwd=root, env=env, text=True,
                           capture_output=True, timeout=50)
        value = {'argv': list(map(str, argv)), 'exit': q.returncode,
                 'stdout': q.stdout, 'stderr': q.stderr}
        results['commands'].append(value)
        if ok:
            assert q.returncode == 0, value
        return value

    def cli(*argv):
        return json.loads(run(['pctl', *argv])['stdout'])

    def check(name, condition):
        results['checks'].append({'name': name, 'pass': bool(condition)})
        print(('PASS ' if condition else 'FAIL ') + name, flush=True)
        assert condition, name

    def request(name, *argv, ok=True):
        folder = root / name
        token = uuid.uuid4().hex
        pending = folder / f'pending-{token}'
        write(pending, list(map(str, argv)))
        pending.rename(folder / f'request-{token}.json')
        response = folder / f'response-{token}.json'
        wait(response.exists, f'{name} response to {argv}', 50)
        value = json.loads(response.read_text())
        results['commands'].append(dict(value, session=name))
        if ok:
            assert value['exit'] == 0, value
        return value

    def received(name):
        path = root / name / 'received.jsonl'
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    try:
        run(['/bin/sh', '-c', 'uname -a; command -v sh bash sha256sum cp chmod mv mkdir ln readlink sed tmux; tmux -V'])
        results['python'] = sys.version
        results['tmux_sha256'] = hashlib.sha256(tmux.read_bytes()).hexdigest()
        package = root / 'package'
        with zipfile.ZipFile(args.zip) as archive:
            name = package_root(archive)
            archive.extractall(package)
        package = package / name
        results['buildinfo'] = (package / 'BUILDINFO.txt').read_text()
        results['package_files'] = {str(p.relative_to(package)): hashlib.sha256(p.read_bytes()).hexdigest()
                                    for p in package.rglob('*') if p.is_file()}
        # zipfile does not restore Unix executable bits; unzip does.
        (package / 'bin/pctl').chmod(0o755)
        run(['/bin/sh', package / 'install.sh'])
        check('installed msg links to pctl', os.readlink(home / '.local/bin/msg') == 'pctl')
        check('installed binary matches published binary',
              (home / '.local/bin/pctl').read_bytes() == (package / 'bin/pctl').read_bytes())
        results['guide_discovery'] = {'codex_on_path': shutil.which('codex', path=env['PATH']),
                                     'fresh_codex_home': (home / '.codex').exists(),
                                     'installed_guides': list(map(str, home.glob('.*/*/pctl/SKILL.md'))),
                                     'note': 'No real harness installed or invoked in package-only transport baseline.'}
        projects = {}
        for name in ('one', 'two'):
            folder = root / ('project-' + name)
            folder.mkdir()
            projects[name] = cli('project', 'add', '--name', name, '--root', folder)
        sessions = {}
        participants = [('sender', 'one'), ('other', 'two')] if args.session_add_only else [
            ('sender', 'one'), ('same', 'one'), ('other', 'two')]
        for name, project in participants:
            folder = root / name
            folder.mkdir()
            argv = [sys.executable, Path(__file__).resolve(), '--fixture', folder]
            if args.session_add_only:
                view = cli('session', 'add', '--project', projects[project]['id'],
                           '--name', name, '--cwd', folder, '--', *argv)
                inspected = cli('agent', 'inspect', '--agent', view['agent_id'])
                agent, generation = inspected['agent'], inspected['run']
                check(name + ' session add enables input', agent['input_mode'] == 'terminal-line')
            else:
                agent = cli('agent', 'add', '--project', projects[project]['id'], '--name', name,
                            '--cwd', folder, '--adapter', 'generic', '--', *argv)
                cli('agent', 'configure-input', '--agent', agent['id'], '--mode', 'terminal-line')
                generation = cli('agent', 'start', '--agent', agent['id'])
            started.append((agent['id'], generation['id']))
            wait((folder / 'identity.json').exists, name + ' registered fixture starts')
            identity = json.loads((folder / 'identity.json').read_text())
            check(name + ' identity inherited from actual registered launch',
                  identity['context']['PCTL_AGENT_ID'] == agent['id'] and
                  identity['context']['PCTL_RUN_ID'] == generation['id'] and
                  str(identity['pid']) == generation['pid'])
            sessions[name] = {'agent': agent, 'run': generation, 'identity': identity}
        results['sessions'] = sessions
        for target in (('other',) if args.session_add_only else ('same', 'other')):
            nonce = 'ZIP-' + uuid.uuid4().hex
            sent = request('sender', 'msg', target, nonce, ok=False)
            wait(lambda: any(line.endswith(nonce) for line in received(target)),
                 target + ' records exact nonce')
            line = next(line for line in received(target) if line.endswith(nonce))
            check(target + ' receives exact nonce with registered sender/reply address',
                  line.startswith('[from sender ') and 'answer: msg sender ' in line)
            reply = request(target, 'msg', 'sender', 'ACK-' + nonce, ok=False)
            wait(lambda: any(line.endswith('ACK-' + nonce) for line in received('sender')),
                 'sender receives exact acknowledgment from ' + target)
            check(target + ' round trip uses installed msg children',
                  sent['parent'] == sessions['sender']['identity']['pid'] and
                  reply['parent'] == sessions[target]['identity']['pid'])
            results.setdefault('transport', []).append({'target': target, 'nonce': nonce,
                    'send': sent, 'receipt': line, 'reply': reply,
                    'ack': next(line for line in received('sender') if line.endswith('ACK-' + nonce))})
            run(['pctl', 'session', 'read', target, '--lines', '40'])
        run(['pctl', 'help', 'msg'])
    except Exception:
        results['error'] = traceback.format_exc()
        print(results['error'], flush=True)
    finally:
        for agent, generation in reversed(started):
            run(['pctl', 'agent', 'terminate', '--agent', agent, '--expected-run', generation], ok=False)
        socket = state / 'tmux.sock'
        if socket.exists():
            run([tmux, '-S', socket, 'kill-server'], ok=False)
        time.sleep(.3)
        processes = subprocess.run(['/bin/ps', '-eo', 'pid=,ppid=,args='], env=env,
                                   text=True, capture_output=True, check=True).stdout
        # The driver and its parent shell may name the evidence path; only fixtures/server count.
        leaked = [line for line in processes.splitlines()
                  if (str(Path(__file__).resolve()) + ' --fixture ' + str(root)) in line or
                  ('tmux' in line and str(socket) in line and 'kill-server' not in line)]
        probe = run([tmux, '-S', socket, 'list-sessions'], ok=False)
        results['cleanup'] = {'leaked': leaked, 'tmux_socket_exists': socket.exists(),
                              'server_probe_exit': probe['exit']}
        results['passed'] = not results.get('error') and not leaked and probe['exit'] != 0
        write(root / 'result.json', results)
        print('RESULT ' + str(root / 'result.json'), flush=True)
    return 0 if results['passed'] else 1


if __name__ == '__main__':
    if len(sys.argv) == 3 and sys.argv[1] == '--fixture':
        fixture(sys.argv[2])
    else:
        sys.exit(main())
