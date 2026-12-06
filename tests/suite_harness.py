"""Set test mode, private harness stores, and own registered roots/PIDs and launched groups.

A detached daemon or setsid child must register its PID or private root separately.
Unregistered descendants that escape these groups are outside the cleanup contract.
Only REAL_STORE_SUITES, the manual real-harness/SSH checks, keep their invoking environment.
"""
import atexit
import errno
import json
import os
import pathlib
import signal
import shutil
import stat
import subprocess
import sys
import tempfile
import time


os.environ['TESTING_PCTL'] = '1'
REAL_STORE_SUITES = ('real_delivery_check.py', 'real_cleanup_hold_check.py', 'claude_prompt_delivery.py', 'claude_firstprompt_real.py', 'page_live_tailnet.py', 'harness_names_real.py', 'app_zoom_real.py', 'remote_tui_measure.py', 'herdr_msg_real.py', 'herdr_restore_real.py', 'poh_real.py', 'coexist_real.py', 'router_real.py')
_guard = None


def wait_for(condition, seconds, message):
    end = time.monotonic() + seconds
    while True:
        value = condition()
        if value:
            return value
        left = end - time.monotonic()
        if left <= 0:
            raise AssertionError(f'timed out after {seconds}s waiting for {message}')
        time.sleep(min(.05, left))


def remains(condition, seconds, message):
    """Negative and stability checks must observe their whole window, even when already true."""
    end = time.monotonic() + seconds
    while True:
        assert condition(), f'while observing {message} for {seconds}s'
        left = end - time.monotonic()
        if left <= 0:
            return
        time.sleep(min(.05, left))


def next_second():
    now = int(time.time())
    wait_for(lambda: int(time.time()) > now, 2, 'next timestamp second')


def wait_stable(read, quiet, seconds, message):
    value, changed = read(), time.monotonic()
    def settled():
        nonlocal value, changed
        current = read()
        if current != value:
            value, changed = current, time.monotonic()
        return time.monotonic() - changed >= quiet
    wait_for(settled, seconds, message)
    return value


def wait_for_focus(state, cell, count=1):
    def focused():
        found = 0
        for path in (pathlib.Path(state) / 'viewers').glob('*.json'):
            try:
                record = json.loads(path.read_text())
                pid = record.get('pid')
                if record.get('cell') != cell or not record.get('start') or not isinstance(pid, str) or not pid.isascii() or not pid.isdecimal():
                    continue
                # Match Core's viewer token: C-locale lstart on macOS, kernel start ticks on Linux.
                if sys.platform == 'darwin':
                    start = subprocess.run(['ps', '-o', 'lstart=', '-p', pid], env=dict(os.environ, LC_ALL='C'),
                                           text=True, capture_output=True, timeout=5).stdout.strip()
                else:
                    start = pathlib.Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()[19]
                found += bool(start) and record['start'] == start
            except (OSError, ValueError, IndexError):
                continue
        return found >= count
    wait_for(focused, 15, f'{count} viewer focus records for cell {cell}')


def wait_for_documents(cli, screen, folder, env, **where):
    marker = pathlib.Path(folder) / '.suite-list-ready.md'
    marker.write_text('# Suite list ready\n')
    doc = cli('show', marker, '--title', 'LIST-READY', env=env, **where)
    wait_for(lambda: 'LIST-READY' in screen(), 12, 'initial document list reaching the app')
    cli('show', '--done', doc['id'], env=env, **where)
    wait_for(lambda: 'LIST-READY' not in screen(), 12, 'document list marker retired')


def _birth(pid):
    return subprocess.run(['ps', '-o', 'lstart=', '-p', str(pid)], text=True,
                          capture_output=True, timeout=5).stdout.strip()


def _descendants(pids):
    rows = subprocess.run(['ps', '-axo', 'pid=,ppid=,lstart='], text=True,
                          capture_output=True, check=True, timeout=5).stdout.splitlines()
    processes = [line.split(None, 2) for line in rows]
    owned = set(map(str, pids))
    while True:
        found = {pid for pid, parent, _ in processes if parent in owned} - owned
        if not found:
            return [dict(pid=int(pid), birth=birth.strip()) for pid, _, birth in processes if pid in owned]
        owned.update(found)


class _Cleanup:
    def __init__(self):
        self.owner = os.getpid()
        self.environment = None
        read, write = os.pipe()
        try:
            # A pipe closes even on SIGKILL; the watcher has its own session and no writable copy.
            self.process = subprocess.Popen([sys.executable, __file__, str(read)], pass_fds=(read,),
                                            start_new_session=True, stdin=subprocess.DEVNULL,
                                            stdout=subprocess.DEVNULL)
        except BaseException:
            os.close(write)
            raise
        finally:
            os.close(read)
        self.pipe = os.fdopen(write, 'w', buffering=1)
        atexit.register(self.close)
        for sig in (signal.SIGINT, signal.SIGTERM):
            previous = signal.getsignal(sig)
            def interrupted(signum, frame, previous=previous):
                self.close()
                if callable(previous):
                    previous(signum, frame)
                else:
                    raise SystemExit(128 + signum)
            signal.signal(sig, interrupted)

    def add(self, **resource):
        self.pipe.write(json.dumps(resource) + '\n')

    def isolate(self, tmux):
        if self.environment is not None or pathlib.Path(sys.argv[0]).name in REAL_STORE_SUITES:
            return
        self.environment = pathlib.Path(tempfile.mkdtemp(prefix='pctl-suite-env-', dir=os.path.realpath('/tmp')))
        self.add(root=str(self.environment), tmux=str(tmux) if tmux else None, remove=True)
        home = self.environment / 'home'
        for directory in (home, home / '.config', home / '.cache', home / '.local/share', home / '.local/state', home / '.Trash'):
            directory.mkdir(parents=True, exist_ok=True, mode=0o700)
        for key in list(os.environ):
            if key == 'PCTL_BROWSER':
                continue
            if key.startswith(('PCTL_', 'HERDR_', 'MSG_HERDR_', 'TMUX', 'SSH_', 'XDG_', 'CODEX_', 'CLAUDE_', 'OPENCODE_', 'MDV_')) or key in ('BASH_ENV', 'ENV', 'ZDOTDIR', 'CLAUDECODE'):
                del os.environ[key]
        os.environ.update(HOME=str(home), XDG_CONFIG_HOME=str(home / '.config'),
                          XDG_CACHE_HOME=str(home / '.cache'), XDG_DATA_HOME=str(home / '.local/share'),
                          XDG_STATE_HOME=str(home / '.local/state'), CODEX_HOME=str(home / '.codex'),
                          CLAUDE_CONFIG_DIR=str(home / '.claude'), PCTL_STANDALONE='1')

    def close(self):
        if os.getpid() != self.owner or self.pipe.closed:
            return
        self.pipe.close()
        try:
            code = self.process.wait(timeout=30)
        except subprocess.TimeoutExpired:
            print('suite cleanup watcher timed out', file=sys.stderr)
            os._exit(1)
        if code:
            print(f'suite cleanup failed: watcher exit {code}', file=sys.stderr)
            os._exit(1)


def _cleanup():
    global _guard
    if _guard is None:
        _guard = _Cleanup()
    return _guard


def mkdtemp(*args, tmux=None, isolate=True, **kwargs):
    guard = _cleanup()
    if isolate:
        guard.isolate(tmux)
    root = tempfile.mkdtemp(*args, **kwargs)
    guard.add(root=os.path.realpath(root), tmux=str(tmux) if tmux else None)
    return root


def own_pid(pid):
    """Register an existing detached process with its current identity."""
    _cleanup().add(pid=pid, birth=_birth(pid))


def own_child(write=None):
    """The child retains the liveness writer until its group guardian registers itself."""
    write = _guard.pipe.fileno() if write is None else write
    group = os.getpid()
    if os.getpgrp() != group:
        raise RuntimeError('suite child must lead its own process group')
    # shortcut: descendants that detach need their own PID/root registration; add OS tracking if suites require arbitrary escapes.
    previous_mask = signal.pthread_sigmask(signal.SIG_BLOCK, (signal.SIGHUP, signal.SIGINT, signal.SIGTERM))
    try:
        guardian = os.fork()
        if guardian == 0:
            try:
                if os.fork():
                    os._exit(0)
            except OSError:
                os._exit(1)
            for sig in (signal.SIGHUP, signal.SIGINT, signal.SIGTERM):
                signal.signal(sig, signal.SIG_IGN)
            signal.pthread_sigmask(signal.SIG_SETMASK, previous_mask)
            for fd in {int(fd) for fd in os.listdir('/dev/fd')} - {write}:
                try:
                    os.close(fd)
                except OSError:
                    pass
            try:
                os.write(write, (json.dumps(dict(pid=os.getpid(), group=group)) + '\n').encode())
            except OSError:
                os.killpg(group, signal.SIGKILL)
            os.close(write)
            # A neutral argv: the guardian must not look like a conversation holder to `ps`.
            os.execv(sys.executable, [sys.executable, '-c', 'import signal; signal.pause()'])
        _, status = os.waitpid(guardian, 0)
        if status:
            raise OSError(errno.ECHILD, 'suite group guardian failed to start')
        os.close(write)
    finally:
        signal.pthread_sigmask(signal.SIG_SETMASK, previous_mask)


def Popen(argv, **kwargs):
    guard = _cleanup()
    read, error = os.pipe()
    passed = tuple(kwargs.get('pass_fds', ()))
    kwargs['pass_fds'] = (*passed, guard.pipe.fileno(), error)
    kwargs['start_new_session'] = True
    try:
        process = subprocess.Popen([sys.executable, __file__, '--child', str(guard.pipe.fileno()),
                                    str(error), *map(os.fspath, argv)], **kwargs)
    except BaseException:
        os.close(read)
        raise
    finally:
        os.close(error)
    try:
        with os.fdopen(read, 'rb') as pipe:
            failed = pipe.read()
    except BaseException:
        process.kill()
        process.wait()
        raise
    if failed:
        process.wait()
        failure = json.loads(failed)
        raise OSError(failure['errno'], failure['message'], failure['filename'])
    process.args = argv
    return process


def stop_tmux(tmux, socket, **options):
    """Wait for the old server and its children before reusing its socket or state."""
    args = [str(tmux), '-S', str(socket)]
    pids = subprocess.run(args + ['list-panes', '-a', '-F', '#{pid} #{pane_pid}'],
                          text=True, capture_output=True, timeout=5, env=options.get('env')).stdout.split()
    children = _descendants(pids) if pids else []
    for child in children:
        _cleanup().add(**child)
    options.setdefault('timeout', 5)
    if not any(key in options for key in ('stdout', 'stderr', 'capture_output')):
        options['capture_output'] = True
    result = subprocess.run(args + ['kill-server'], **options)
    end = time.monotonic() + 10
    # Let viewers finish saving before ending fixture children that ignore hangup.
    escalation = iter((signal.SIGTERM, signal.SIGKILL))
    while children:
        remaining = []
        for child in children:
            status = subprocess.run(['ps', '-o', 'stat=,lstart=', '-p', str(child['pid'])],
                                    text=True, capture_output=True, timeout=5).stdout.strip().split(None, 1)
            if status and not status[0].startswith('Z') and status[1] == child['birth']:
                remaining.append(child)
        children = remaining
        if not children:
            break
        if time.monotonic() >= end:
            how = next(escalation, None)
            if how is None:
                raise TimeoutError(f'tmux processes {[child["pid"] for child in children]} did not exit before state reuse: {socket}')
            for child in children:
                if _birth(child['pid']) == child['birth']:
                    try:
                        os.kill(child['pid'], how)
                    except ProcessLookupError:
                        pass
            end = time.monotonic() + 1
        time.sleep(.05)
    return result


def _processes():
    """Bulk discovery snapshot; a destructive action still requires a fresh birth identity."""
    rows = subprocess.run(['ps', '-axo', 'pid=,pgid=,stat=,lstart='], text=True,
                          capture_output=True, check=True, timeout=5).stdout.splitlines()
    return {int(pid): (int(pgid), stat, birth.strip()) for pid, pgid, stat, birth in (line.split(None, 3) for line in rows)}


def _watch(read):
    roots, children = [], []
    with os.fdopen(read) as pipe:
        for line in pipe:
            resource = json.loads(line)
            if 'pid' in resource and 'birth' not in resource:
                resource['birth'] = _birth(resource['pid'])
            (roots if 'root' in resource else children).append(resource)
    failed = False
    killed = {}
    live = _processes()
    for resource in list(children):
        if 'group' not in resource or not resource['birth'] or live.get(resource['pid'], (0, '', ''))[2] != resource['birth']:
            continue
        try:
            group = resource['group']
            if os.getpgid(resource['pid']) != group or os.getsid(resource['pid']) != group:
                continue
            if _birth(resource['pid']) != resource['birth']:
                continue
            os.killpg(group, signal.SIGKILL)
            killed.update((pid, birth) for pid, (pgid, _, birth) in live.items() if pgid == group)
        except ProcessLookupError:
            pass
    for resource in reversed(roots):
        if not resource['tmux']:
            continue
        for path in pathlib.Path(resource['root']).rglob('*'):
            try:
                if path.is_symlink() or not stat.S_ISSOCK(path.stat().st_mode):
                    continue
                panes = subprocess.run([resource['tmux'], '-S', str(path), 'list-panes', '-a', '-F', '#{pid} #{pane_pid}'],
                                       text=True, capture_output=True, timeout=5).stdout.split()
                children.extend(_descendants(panes))
                subprocess.run([resource['tmux'], '-S', str(path), 'kill-server'],
                               capture_output=True, timeout=5)
                check = subprocess.run([resource['tmux'], '-S', str(path), 'list-sessions'],
                                       capture_output=True, timeout=5)
                if check.returncode == 0:
                    raise RuntimeError(f'tmux server survived cleanup: {path}')
            except FileNotFoundError:
                continue
            except (OSError, RuntimeError, subprocess.TimeoutExpired) as error:
                print(f'suite cleanup: {error}', file=sys.stderr)
                failed = True
    live = _processes()
    alive = lambda pid, birth: bool(birth) and live.get(pid, (0, '', ''))[2] == birth
    children.extend(_descendants(r['pid'] for r in children if alive(r['pid'], r['birth'])))
    live = _processes()
    for resource in reversed(children):
        pid = resource['pid']
        if killed.get(pid) == resource['birth'] or not alive(pid, resource['birth']):
            continue
        try:
            group = os.getpgid(pid)
            if _birth(pid) != resource['birth']:
                continue
            if group == pid:
                os.killpg(pid, signal.SIGKILL)
            else:
                os.kill(pid, signal.SIGKILL)
            killed[pid] = resource['birth']
        except ProcessLookupError:
            pass
    end = time.monotonic() + 10
    while killed:
        live = _processes()
        for pid, birth in list(killed.items()):
            _, state, now = live.get(pid, (0, 'Z', ''))
            if state.startswith('Z') or now != birth:
                del killed[pid]
        if not killed:
            break
        if time.monotonic() >= end:
            print(f'suite cleanup: owned processes survived: {list(killed)}', file=sys.stderr)
            failed = True
            break
        time.sleep(.05)
    if not failed:
        for resource in roots:
            if resource.get('remove'):
                try:
                    shutil.rmtree(resource['root'])
                except FileNotFoundError:
                    pass
    return int(failed)


def session_fixture(*argv):
    """Keep inert native profiles callable without teaching the program a test protocol."""
    return [sys.executable, str(pathlib.Path(__file__).resolve()), '--session', *map(str, argv)]


def caller_script(script):
    """Let a shell fixture service calls without consuming or changing its terminal input."""
    import re, shlex, shutil
    _, rest = script.split('\n', 1)
    loop = re.search(r'while IFS= read -r (line|l); do', rest)
    assert loop is not None
    poll = '''while true; do
  for _pctl_request in "$_pctl_calls"/*; do
    [ -L "$_pctl_request" ] || continue
    PYTHON "$(readlink "$_pctl_request")"
    rm "$_pctl_request"
  done
  _pctl_chunk=''
  if IFS= read -r -t .05 _pctl_chunk; then
    VARIABLE="$_pctl_partial$_pctl_chunk"; _pctl_partial=''
  else
    _pctl_status=$?
    [ "$_pctl_status" -gt 128 ] || break
    _pctl_partial="$_pctl_partial$_pctl_chunk"; continue
  fi
'''.replace('PYTHON', shlex.quote(sys.executable)).replace('VARIABLE', loop[1])
    rest = rest[:loop.start()] + poll + rest[loop.end():]
    return '#!' + shutil.which('bash') + '\n_pctl_calls="$PCTL_STATE/test-callers/$PCTL_RUN_ID"\nmkdir -p "$_pctl_calls"\n_pctl_partial=\'\'\n' + rest


def _serve_session(parent):
    os.setsid()
    calls = pathlib.Path(os.environ['PCTL_STATE']) / 'test-callers' / os.environ['PCTL_RUN_ID']
    assert os.environ.get('TESTING_PCTL') == '1' and calls.resolve().is_relative_to(pathlib.Path(os.path.realpath('/tmp')))
    calls.mkdir(parents=True, exist_ok=True)
    (calls / 'pid').write_text(str(os.getpid()))
    children = []
    while os.getppid() == parent:
        if (calls / 'stop').exists():
            break
        for request in calls.iterdir():
            if not request.is_symlink():
                continue
            children.append(subprocess.Popen([sys.executable, str(request.resolve())]))
            request.unlink()
        children = [child for child in children if child.poll() is None]
        time.sleep(.01)
    for child in children:
        child.wait(timeout=5)
    (calls / 'pid').unlink()
    (calls / 'stop').unlink(missing_ok=True)
    calls.rmdir()
    os._exit(0)


def _session_fixture(argv):
    parent = os.getpid()
    if os.fork():
        os.execvpe(argv[0], argv, os.environ)
    _serve_session(parent)


def stop_session_fixture(state, run):
    """A restart probe must first finish its own background caller runner."""
    calls = pathlib.Path(state) / 'test-callers' / run
    try:
        pid = int((calls / 'pid').read_text())
        (calls / 'stop').touch()
    except FileNotFoundError:
        return  # An interrupted native worker already took its caller runner with it.
    wait_for(lambda: not calls.exists(), 5, 'caller runner to stop')
    def gone():
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return True
        status = subprocess.run(['ps', '-o', 'stat=', '-p', str(pid)], text=True, capture_output=True, timeout=5).stdout.strip()
        return not status or status.startswith('Z')
    wait_for(gone, 5, 'caller runner to exit')


def run_in_session(argv, env, *, input=None, cwd=None, timeout=60, state=None, tmux=None):
    """Run an agent-door check under its fake harness; environment claims alone are not identity."""
    import json, pathlib, subprocess, tempfile, time
    agent = env.get('PCTL_AGENT_ID')
    if not agent:
        return None
    state = pathlib.Path(state or argv[argv.index('--state') + 1])
    registry = json.loads((state / 'registry.json').read_text())
    run = next((r for r in registry['runs'] if r['agent_id'] == agent), None)
    if not run:
        return None
    assert env.get('TESTING_PCTL') == '1' and state.resolve().is_relative_to(pathlib.Path(os.path.realpath('/tmp')))
    tmux = tmux or argv[argv.index('--tmux') + 1]
    with tempfile.TemporaryDirectory(prefix='caller-', dir=state.parent) as directory:
        directory = pathlib.Path(directory)
        response = directory / 'response.json'
        request = directory / 'request.json'
        request.write_text(json.dumps(dict(argv=list(map(str, argv)), env=dict(env), input=input, cwd=str(cwd) if cwd else None)))
        request.chmod(0o600)
        script = directory / 'call.py'
        script.write_text('''import json, os, pathlib, subprocess
p = pathlib.Path(__file__).parent
request = json.loads((p / 'request.json').read_text())
environment = dict(request['env'])
for key in ('PCTL_BIN', 'PCTL_AGENT_ID', 'PCTL_RUN_ID', 'PCTL_PROJECT_ID', 'PCTL_STATE', 'PCTL_TMUX', 'TESTING_PCTL'):
    if key in os.environ:
        environment.setdefault(key, os.environ[key])
q = subprocess.run(request['argv'], env=environment, input=request['input'], cwd=request['cwd'], text=True, capture_output=True)
# Renamed into place: the waiting reader takes the file as soon as it exists.
(p / 'response.tmp').write_text(json.dumps(dict(code=q.returncode, out=q.stdout, err=q.stderr)))
(p / 'response.tmp').replace(p / 'response.json')
''')
        command = [tmux, '-S', str(state / 'tmux.sock'), 'send-keys', '-t', run['pane']]
        calls = state / 'test-callers' / run['id']
        profile = next(a for a in registry['agents'] if a['id'] == agent)
        if '--session' in profile['argv'] and str(pathlib.Path(__file__).resolve()) in profile['argv']:
            wait_for(calls.is_dir, 5, 'session fixture caller')
        call_link = None
        if calls.is_dir():
            # Raw editors can service a probe without changing the draft or status under test.
            call_link = calls / directory.name
            call_link.symlink_to(script)
        else:
            if pathlib.Path(profile['argv'][0]).name in ('bash', 'sh', 'zsh'):
                import shlex
                text = shlex.join([sys.executable, str(script)])
            else:
                text = '__pctl_test_call__ ' + str(script)
            subprocess.run([*command, '-l', text], env=env, check=True, capture_output=True)
            subprocess.run([*command, 'Enter'], env=env, check=True, capture_output=True)
        deadline = time.monotonic() + timeout
        while (not response.exists() or call_link is not None and call_link.exists()) and time.monotonic() < deadline:
            time.sleep(.05)
        assert response.exists(), f'fake harness did not run its caller probe: {run["pane"]}'
        result = json.loads(response.read_text())
        return subprocess.CompletedProcess(argv, result['code'], result['out'], result['err'])


if __name__ == '__main__':
    if sys.argv[1] == '--run-in-session':
        request = json.load(sys.stdin)
        result = run_in_session(request['argv'], request['env'])
        assert result is not None, 'session caller required'
        sys.stdout.write(result.stdout)
        sys.stderr.write(result.stderr)
        sys.exit(result.returncode)
    elif sys.argv[1] == '--session':
        _session_fixture(sys.argv[2:])
    elif sys.argv[1] == '--child':
        write, error = map(int, sys.argv[2:4])
        argv = sys.argv[4:]
        try:
            own_child(write)
            if error >= 0:
                os.set_inheritable(error, False)
            os.execvpe(argv[0], argv, os.environ)
        except OSError as failure:
            if error >= 0:
                os.write(error, json.dumps(dict(errno=failure.errno, message=failure.strerror,
                                                filename=argv[0], code=errno.errorcode.get(failure.errno))).encode())
            os._exit(127)
    else:
        sys.exit(_watch(int(sys.argv[1])))
elif pathlib.Path(sys.argv[0]).name not in REAL_STORE_SUITES:
    _cleanup().isolate(shutil.which('tmux'))
