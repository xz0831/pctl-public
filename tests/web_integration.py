#!/usr/bin/env python3
"""Phone web with private temporary tmux state and fake harnesses: cookies, live token
rotation, input scope, bounded slow clients, API behavior and sanitized access logs.
doors: keys phone
"""
from suite_harness import stop_tmux, Popen, mkdtemp
import argparse, json, os, pathlib, secrets, socket, subprocess, tempfile, time, urllib.error, urllib.request
import suite_harness
p = argparse.ArgumentParser(); p.add_argument('--bin', required=True); p.add_argument('--tmux', required=True); p.add_argument('--report', required=True); a = p.parse_args()
B = str(pathlib.Path(a.bin).resolve()); T = str(pathlib.Path(a.tmux).resolve())
root = pathlib.Path(mkdtemp(prefix='pctl-web-', dir=os.path.realpath('/tmp'), tmux=T)); state = root / 's'; results = []
bindir = root / 'bin'; bindir.mkdir()
FAKE = r'''#!/bin/bash
if [ "$(basename "$PWD")" = b-block ]; then echo "Do you want to proceed?"; echo "❯ 1. Yes"; fi
if [ "$(basename "$PWD")" = m-menu ]; then echo "Update available"; echo "› 1. Update now"; echo "  2. Skip"; fi
echo "> "
while IFS= read -r line; do echo "got: $line"; echo "> "; done
'''
for name in ('plain', 'claude'):
    fake = FAKE.replace('echo "> "', "printf '❯ '") if name == 'claude' else FAKE
    (bindir / name).write_text(fake); (bindir / name).chmod(0o755)
ENV = dict(os.environ, PCTL_STANDALONE='1')
OUTSIDE = {k: v for k, v in os.environ.items() if not k.startswith('PCTL_STANDALONE')}
OUTSIDE['XDG_CONFIG_HOME'] = '/nonexistent-pctl-config'  # no [server] start_env either
def cli(*args, ok=True):
    q = subprocess.run([B, '--state', str(state), '--tmux', T, *map(str, args)], text=True, capture_output=True, timeout=30, env=ENV)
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
TOKEN = secrets.token_hex(24)
tok = root / 'token'; tok.write_text(TOKEN + '\n'); tok.chmod(0o600)
def web(st, listen, token_file, *extra):
    return Popen([B, '--state', str(st), '--tmux', T, 'web', '--listen', listen, '--token-file', str(token_file), *extra],
                            text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=OUTSIDE)
def call(base, path, body=None, token=TOKEN, method='POST', raw=None, cookie=None):
    data = raw if raw is not None else (None if method == 'GET' else json.dumps(body or {}).encode())
    req = urllib.request.Request(base + path, data=data, method=method)
    if method == 'POST': req.add_header('Content-Type', 'application/json'); req.add_header('X-PCTL', '1')
    if token: req.add_header('Authorization', 'Bearer ' + token)
    if cookie: req.add_header('Cookie', cookie)
    try:
        with urllib.request.urlopen(req, timeout=15) as r: return r.status, dict(r.headers), r.read().decode()
    except urllib.error.HTTPError as e: return e.code, dict(e.headers), e.read().decode()
servers = []
try:
    def refusals():
        for listen in ('0.0.0.0:0', '[::]:0', '192.168.1.5:0', '8.8.8.8:0'):
            q = web(state, listen, tok); out, err = q.communicate(timeout=15)
            assert q.returncode != 0 and 'refused' in err and out == '', (listen, err)
        loose = root / 'loose'; loose.write_text(TOKEN); loose.chmod(0o644)
        q = web(state, '127.0.0.1:0', loose); _, err = q.communicate(timeout=15)
        assert q.returncode != 0 and '0600' in err and TOKEN not in err, err
        short = root / 'short'; short.write_text('abc'); short.chmod(0o600)
        q = web(state, '127.0.0.1:0', short); _, err = q.communicate(timeout=15)
        assert q.returncode != 0 and '32' in err, err
    case('refuses 0.0.0.0, ::, LAN and public addresses, loose and short token files', refusals)
    def sessions():
        cli('session', 'add', '--name', 'p-shell', '--cwd', cwd('p-shell'), '--project', 'demo', '--', bindir / 'plain')
        cli('session', 'add', '--name', 'a-agent', '--cwd', cwd('a-agent'), '--project', 'demo', '--', bindir / 'claude')
        cli('session', 'add', '--name', 'b-block', '--cwd', cwd('b-block'), '--project', 'demo', '--', bindir / 'plain')
        cli('session', 'add', '--name', 'm-menu', '--cwd', cwd('m-menu'), '--project', 'demo', '--', bindir / 'plain')
        assert until(lambda: cli('session', 'get', 'b-block')['status'] == 'blocked')
        assert until(lambda: cli('session', 'get', 'm-menu')['status'] == 'blocked'), 'a numbered menu waits for a person'
        assert until(lambda: cli('session', 'get', 'p-shell')['status'] == 'idle')
    case('fake sessions: one idle, one blocked by a question, one by a numbered menu', sessions)
    w = web(state, '127.0.0.1:0', tok); servers.append(w)
    base = 'http://' + json.loads(w.stdout.readline())['listening']
    def page():
        code, h, body = call(base, '/', method='GET', token=None)
        assert code == 200 and '<title>PCTL</title>' in body, (code, body[:80])
        assert "default-src 'none'" in h['Content-Security-Policy'] and h['Cache-Control'] == 'no-store', h
        assert call(base, '/app.js', method='GET', token=None)[0] == 200 and call(base, '/app.css', method='GET', token=None)[0] == 200
        assert call(base, '/nope', method='GET', token=None)[0] == 404
        assert call(base, '/api/sessions', method='GET')[0] == 404, 'the API is POST only'
    case('page, script and style are served without data; unknown paths are 404', page)
    def auth():
        t = time.monotonic()
        assert call(base, '/api/sessions', token=None)[0] == 401
        assert call(base, '/api/sessions', token=TOKEN[:-1] + 'x')[0] == 401
        assert time.monotonic() - t >= 2, 'each refusal waits a second'
    case('API calls without the right token are refused, slowly', auth)
    def listing():
        code, _, body = call(base, '/api/sessions')
        v = json.loads(body); assert code == 200, body
        assert {s['name']: s['status'] for s in v} == {'p-shell': 'idle', 'a-agent': 'idle', 'b-block': 'blocked', 'm-menu': 'blocked'}, v
        assert all(set(s) == {'name', 'agent_id', 'run_id', 'conversation', 'cwd', 'project', 'harness', 'status', 'branch', 'stalled', 'queue', 'project_main', 'viewer', 'delivery_error'} for s in v), v
        assert all(s['delivery_error'] is None for s in v), v
        for session in v:
            registered = cli('session', 'get', session['name'])
            assert all(session[key] == registered[key] for key in ('agent_id', 'run_id', 'conversation', 'cwd')), (session, registered)
    case('lists the exact session summary schema with registered mobile identities', listing)
    def cookies_and_rotation():
        code, headers, _ = call(base, '/api/login')
        cookie = headers['Set-Cookie'].split(';')[0]
        assert code == 200 and 'HttpOnly' in headers['Set-Cookie'] and 'SameSite=Strict' in headers['Set-Cookie']
        assert 'Secure' not in headers['Set-Cookie'], 'direct HTTP has no Secure flag'
        assert call(base, '/api/sessions', token=None, cookie=cookie)[0] == 200
        assert call(base, '/api/logout', token=None, cookie=cookie)[0] == 200
        assert call(base, '/api/sessions', token=None, cookie=cookie)[0] == 401
        cookie = call(base, '/api/login')[1]['Set-Cookie'].split(';')[0]
        rotated = secrets.token_hex(24)
        tok.write_text(rotated)
        assert call(base, '/api/sessions')[0] == 401
        assert call(base, '/api/sessions', token=None, cookie=cookie)[0] == 200
        assert call(base, '/api/sessions', token=rotated)[0] == 200
        tok.chmod(0o644)
        assert call(base, '/api/sessions', token=rotated)[0] == 401
        tok.chmod(0o600); tok.write_text(TOKEN)
        script = call(base, '/app.js', method='GET', token=None)[2]
        assert "localStorage.removeItem('pctl-token')" in script
        assert "localStorage.setItem('pctl-token'" not in script and "localStorage.getItem('pctl-token'" not in script
        assert "api('/api/login', {}, token)" in script
        cookie = call(base, '/api/login')[1]['Set-Cookie'].split(';')[0]
        other = web(state, '127.0.0.1:0', tok); servers.append(other)
        other_base = 'http://' + json.loads(other.stdout.readline())['listening']
        assert call(other_base, '/api/sessions', token=None, cookie=cookie)[0] == 200, 'device survives another listener process'
        assert call(base, '/api/sessions?secret-query-value=hello')[0] == 404
        assert call(base, '/' + TOKEN, method='GET')[0] == 404
    case('cookie flags, logout, token rotation and permission change without restart; no stored bearer', cookies_and_rotation)
    def concurrency():
        host, port = base.removeprefix('http://').split(':'); address = (host, int(port))
        stalled = socket.create_connection(address); stalled.sendall(b'POST /api/login HTTP/1.1\r\n')
        try:
            start = time.monotonic()
            assert call(base, '/', method='GET', token=None)[0] == 200
            assert time.monotonic() - start < 1, 'stalled header blocks another client'
        finally: stalled.close()
        # A body trickled more often than a socket timeout still has one absolute deadline.
        trickle = socket.create_connection(address)
        trickle.sendall(b'POST /api/login HTTP/1.1\r\nContent-Length: 100\r\n\r\n')
        start = time.monotonic()
        while time.monotonic() - start < 14:
            trickle.sendall(b'x'); time.sleep(0.5)
        trickle.settimeout(3)
        assert b'400' in trickle.recv(1024)
        assert time.monotonic() - start < 16.5
        trickle.close()
        assert until(lambda: call(base, '/', method='GET', token=None)[0] == 200)
        sockets = [socket.create_connection(address) for _ in range(8)]
        try:
            for conn in sockets: conn.sendall(b'GET / HTTP/1.1\r\n')
            time.sleep(0.2)
            # A pool that stays full turns a request away once the short wait for a handler is over.
            start = time.monotonic()
            assert call(base, '/', method='GET', token=None)[0] == 503
            assert time.monotonic() - start < 3
            # A handler that frees during the wait takes the request: a page load still starts.
            def free_one(): time.sleep(0.5); sockets[0].close()
            import threading; threading.Thread(target=free_one).start()
            start = time.monotonic()
            status = call(base, '/', method='GET', token=None)[0]
            assert status == 200, ('a request waits briefly for a busy pool', status, round(time.monotonic() - start, 2))
        finally:
            for conn in sockets: conn.close()
        assert until(lambda: call(base, '/', method='GET', token=None)[0] == 200)
    case('stalled client isolation, absolute body deadline, a full pool waits briefly then 503', concurrency)
    def read_and_type():
        code, _, body = call(base, '/api/screen', {'name': 'p-shell', 'lines': 5})
        assert code == 200 and json.loads(body)['status'] == 'idle' and '> ' in json.loads(body)['text'], body
        code, _, body = call(base, '/api/prompt', {'name': 'p-shell', 'text': 'hello from web 한글'})
        assert code == 400 and 'shell input refused' in body, body
        assert 'hello from web' not in cli('session', 'read', 'p-shell', '--lines', '20')
        allowed = web(state, '127.0.0.1:0', tok, '--allow-shell'); servers.append(allowed)
        allowed_base = 'http://' + json.loads(allowed.stdout.readline())['listening']
        code, _, body = call(allowed_base, '/api/prompt', {'name': 'p-shell', 'text': 'hello from web 한글'})
        assert code == 200 and json.loads(body)['status_before'] == 'idle', body
        assert until(lambda: 'got: hello from web 한글' in json.loads(call(base, '/api/screen', {'name': 'p-shell'})[2])['text'])
        before = json.loads(call(base, '/api/sessions')[2])
        code, _, body = call(base, '/api/session-shell', {'name': 'p-shell', 'allow_shell': True})
        assert code == 400 and '--allow-shell' in json.loads(body)['error'], (code, body)
        assert json.loads(call(base, '/api/sessions')[2]) == before, 'refused creation changed the session list'
        code, _, body = call(allowed_base, '/api/session-shell', {'name': 'p-shell', 'allow_shell': False})
        assert code == 200, (code, body)
        created = cli('session', 'get', json.loads(body)['name'])
        assert created['process'] == 'running' and created['cwd'] == cli('session', 'get', 'p-shell')['cwd'], created
    case('shell screens are readable; input and Exit to shell creation need the listener flag, never a request flag', read_and_type)
    def agent_prompt():
        assert call(base, '/api/prompt', {'name': 'a-agent', 'text': 'hello agent'})[0] == 200
        assert until(lambda: 'got: hello agent' in cli('session', 'read', 'a-agent', '--lines', '20'))
    case('agent input works without --allow-shell', agent_prompt)
    blocked_server = web(state, '127.0.0.1:0', tok, '--allow-shell'); servers.append(blocked_server)
    blocked_base = 'http://' + json.loads(blocked_server.stdout.readline())['listening']
    def blocked():
        code, _, body = call(blocked_base, '/api/prompt', {'name': 'b-block', 'text': 'yes please'})
        assert code == 409 and json.loads(body)['error'].startswith('blocked'), (code, body)
        time.sleep(0.5)
        assert 'yes please' not in cli('session', 'read', 'b-block', '--lines', '20')
        assert call(blocked_base, '/api/prompt', {'name': 'm-menu', 'text': 'hi'})[0] == 409
        assert 'got: hi' not in cli('session', 'read', 'm-menu', '--lines', '20'), 'Enter never reached the menu'
        code, _, body = call(blocked_base, '/api/screen', {'name': 'b-block'})
        assert code == 200 and 'Do you want to proceed?' in json.loads(body)['text'], 'a blocked screen can still be read'
    case('blocked sessions (question or menu) refuse input (409) and are not typed into', blocked)
    def special_keys():
        rawdir=bindir/'raw'; rawdir.mkdir(); reader=rawdir/'claude'; observed=root/'key-bytes'
        reader.write_text('#!/usr/bin/env python3\nimport os,tty\ntty.setraw(0)\nprint("> ",flush=True)\nwhile True:\n data=os.read(0,1024)\n if not data: break\n with open('+repr(str(observed))+',"ab") as f: f.write(data)\n print("KEY "+data.hex()+"\\r\\n> ",flush=True)\n'); reader.chmod(0o755)
        cli('session','add','--name','key-agent','--cwd',cwd('key-agent'),'--project','demo','--',reader)
        assert until(lambda:cli('session','get','key-agent')['status']=='idle')
        expected=b''
        for key,data in [('Escape',b'\x1b'),('Tab',b'\t'),('C-c',b'\x03'),('Left',b'\x1b[D'),('Up',b'\x1b[A'),('Down',b'\x1b[B'),('Right',b'\x1b[C'),('Enter',b'\r')]:
            code,_,body=call(base,'/api/keys',{'name':'key-agent','key':key}); assert code==200,(key,code,body)
            expected+=data
            assert until(lambda:observed.exists() and observed.read_bytes()==expected),(key,observed.read_bytes() if observed.exists() else b'')
        assert call(base,'/api/keys',{'name':'p-shell','key':'Tab'})[0]==400
        assert call(blocked_base,'/api/keys',{'name':'p-shell','key':'Tab'})[0]==200
        for name in ('b-block','m-menu'):
            before=cli('session','read',name,'--lines','30')
            for key in ('Escape','C-c','Tab','Up','Enter'):
                assert call(blocked_base,'/api/keys',{'name':name,'key':key})[0]==409,(name,key)
            assert cli('session','read',name,'--lines','30')==before
        for key in ('y','C-d','Enter C-c',''):
            assert call(base,'/api/keys',{'name':'key-agent','key':key})[0]==400
        request=urllib.request.Request(base+'/api/keys',data=b'{"name":"key-agent","key":"Tab"}',headers={'Content-Type':'application/json','Authorization':'Bearer '+TOKEN,'Origin':'http://other.invalid'},method='POST')
        try: urllib.request.urlopen(request,timeout=5); assert False,'foreign Origin accepted'
        except urllib.error.HTTPError as error: assert error.code==403
    case('special-key row API sends exact bytes, keeps shell/blocked guards, rejects other keys and foreign Origin',special_keys)
    def bad_input():
        assert call(base, '/api/prompt', {'name': 'nobody', 'text': 'x'})[0] == 400
        code, _, body = call(base, '/api/screen', {'name': TOKEN})
        assert code == 400 and TOKEN not in body and '[redacted]' in body, body
        quoted = '"' + 'z' * 40 + '\\'
        tok.write_text(quoted)
        code, _, body = call(base, '/api/screen', {'name': quoted}, token=quoted)
        assert code == 400 and '[redacted]' in body and 'z' * 40 not in body, body
        tok.write_text(TOKEN)
        assert call(base, '/api/prompt', {'name': 'p-shell', 'text': '   '})[0] == 400
        assert call(base, '/api/prompt', raw=b'x' * 100_000)[0] == 400, 'oversized body'
        assert call(base, '/api/sessions')[0] == 200, 'still serving'
    case('unknown names, empty text and oversized bodies are refused; the server keeps serving', bad_input)
    def no_server():
        other = root / 's2'
        w2 = web(other, '127.0.0.1:0', tok); servers.append(w2)
        b2 = 'http://' + json.loads(w2.stdout.readline())['listening']
        code, _, body = call(b2, '/api/sessions')
        assert code == 200 and json.loads(body) == [], body
        assert subprocess.run([T, '-S', str(other / 'tmux.sock'), 'ls'], capture_output=True).returncode != 0, 'no server created'
    case('with no PCTL server it lists nothing and starts none', no_server)
    def unknown_submission():
        d = cwd('u-unknown'); fake = d / 'claude'
        fake.write_text((pathlib.Path(__file__).parent / 'fixtures/tell-editor.py').read_text()); fake.chmod(0o755)
        (d / 'ignore-enter').touch()
        cli('session', 'add', '--name', 'u-unknown', '--cwd', d, '--project', 'fixture', '--', fake, d)
        assert until(lambda: (d / 'draft').exists())
        probe = web(state, '127.0.0.1:0', tok); servers.append(probe)
        probe_base = 'http://' + json.loads(probe.stdout.readline())['listening']
        code, _, body = call(probe_base, '/api/prompt', {'name':'u-unknown', 'text':'web-unknown-fixture'})
        value = json.loads(body)
        assert code == 409 and value['result'] == 'outcome_unknown' and 'check the recipient before resending' in value['error'], (code,body)
        assert (d / 'draft').read_text() == '' and not (d / 'submitted').exists()
    case('unverified Enter is an explicit outcome-unknown response, never a web Sent confirmation', unknown_submission)

    def log():
        w.terminate(); err = w.stderr.read()
        assert 'secret-query-value' not in err and '?secret' not in err
        lines = err.strip().splitlines()
        assert lines and all(l.split()[-1].isdigit() for l in lines), err
        for secret in (TOKEN, 'p-shell', 'a-agent', 'b-block', 'm-menu', 'hello from web', 'yes please'):
            assert secret not in err, secret
    case('the log has method, path and status only: no token, names or text', log)
    pathlib.Path(a.report).write_text(json.dumps({'results': results, 'passed': len(results)}, indent=1))

finally:
    for s in servers: s.kill()
    stop_tmux(T, str(state / 'tmux.sock'), capture_output=True)
