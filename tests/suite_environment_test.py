"""Even a suite that strips XDG overrides must fall back to its private HOME."""
import os
import json
import pathlib
import signal
import subprocess
import sys
import time
import unittest
from suite_harness import Popen, mkdtemp


PROBE = '''
import os, pathlib, sys
saved = dict(os.environ)
sys.path.insert(0, sys.argv[1])
from suite_harness import mkdtemp
home = pathlib.Path(os.environ['HOME'])
assert str(home) != saved['HOME'], 'suite retained the ambient HOME'
assert (home / '.Trash').is_dir(), 'suite cleanup needs its private Trash directory'
assert home.is_dir()
for key in ('XDG_CONFIG_HOME', 'XDG_CACHE_HOME', 'XDG_DATA_HOME', 'XDG_STATE_HOME', 'CODEX_HOME', 'CLAUDE_CONFIG_DIR'):
    assert pathlib.Path(os.environ[key]).is_relative_to(home), key + ' retained an ambient store'
without_xdg = {k: v for k, v in os.environ.items() if not k.startswith('XDG_')}
assert (pathlib.Path(without_xdg['HOME']) / '.config').is_dir()
assert not any(key in os.environ for key in ('MDV_THREADS_FILE', 'PCTL_STATE', 'TMUX', 'BASH_ENV', 'HERDR_ENV', 'HERDR_PANE_ID', 'MSG_HERDR_SESSION'))
assert not any(key.startswith('OPENCODE_') for key in os.environ)
assert os.environ['TESTING_PCTL'] == os.environ['PCTL_STANDALONE'] == '1'
assert os.environ.get('PCTL_BROWSER') == saved['PCTL_BROWSER'], 'suite lost its explicitly selected browser'
assert saved['HOME'] != os.environ['HOME'], 'an explicitly saved manual-runner environment must stay unchanged'
mkdtemp(prefix='pctl-env-probe-')
assert pathlib.Path(os.environ['HOME']) == home, 'setup replaced the import-time store'
'''


class SuiteEnvironment(unittest.TestCase):
    def test_ambient_home_and_store_canaries_do_not_reach_suite_setup(self):
        root = pathlib.Path(mkdtemp(prefix='pctl-env-canary-'))
        account = root / 'account'; account.mkdir()
        env = dict(os.environ, HOME=str(account), XDG_CONFIG_HOME=str(account / 'config'),
                   CODEX_HOME=str(account / 'codex'), CLAUDE_CONFIG_DIR=str(account / 'claude'),
                   MDV_THREADS_FILE=str(account / 'threads'), PCTL_STATE=str(account / 'live-state'),
                   TMUX='synthetic-outside-socket,1,0', BASH_ENV=str(account / 'startup.sh'),
                   OPENCODE_CONFIG=str(account / 'opencode.json'), OPENCODE_CONFIG_CONTENT='{}',
                   PCTL_BROWSER='/fixture/selected-browser', HERDR_ENV='1', HERDR_PANE_ID='w1:p1', MSG_HERDR_SESSION='outside-session')
        probe = subprocess.run([sys.executable, '-c', PROBE, str(pathlib.Path(__file__).resolve().parent)],
                               env=env, capture_output=True, text=True, timeout=15)
        self.assertEqual(probe.returncode, 0, probe.stdout + probe.stderr)

    def test_private_home_leaves_with_normal_or_killed_suite(self):
        root = pathlib.Path(mkdtemp(prefix='pctl-env-lifetime-'))
        here = str(pathlib.Path(__file__).resolve().parent)
        for mode in ('exit', 'kill'):
            with self.subTest(mode=mode):
                ready = root / mode
                code = '''
import sys
sys.path.insert(0, sys.argv[1])
import suite_harness
import os, pathlib, signal
ready = pathlib.Path(sys.argv[2])
temporary = ready.with_suffix('.new')
temporary.write_text(os.environ['HOME'])
temporary.replace(ready)
if sys.argv[3] == 'kill': signal.pause()
'''
                child = Popen([sys.executable, '-c', code, here, str(ready), mode])
                try:
                    end = time.monotonic() + 10
                    while not ready.exists() and child.poll() is None and time.monotonic() < end:
                        time.sleep(.02)
                    self.assertTrue(ready.exists(), 'import did not publish its private home')
                    home = pathlib.Path(ready.read_text())
                    self.assertNotEqual(home, pathlib.Path(os.environ['HOME']))
                    if mode == 'kill':
                        child.send_signal(signal.SIGKILL)
                    child.wait(timeout=15)
                    end = time.monotonic() + 15
                    while home.parent.exists() and time.monotonic() < end:
                        time.sleep(.02)
                    self.assertFalse(home.parent.exists(), 'owned private environment survived suite exit')
                finally:
                    if child.poll() is None:
                        child.kill()
                    child.wait(timeout=15)

    def test_named_manual_runners_keep_their_original_stores(self):
        root = pathlib.Path(mkdtemp(prefix='pctl-env-manual-'))
        for name in ('real_delivery_check.py', 'claude_prompt_delivery.py', 'claude_firstprompt_real.py', 'page_live_tailnet.py', 'harness_names_real.py', 'app_zoom_real.py', 'remote_tui_measure.py', 'herdr_msg_real.py', 'herdr_restore_real.py', 'poh_real.py', 'coexist_real.py', 'router_real.py'):
            with self.subTest(name=name):
                env = dict(os.environ, HOME=str(root), CLAUDE_CONFIG_DIR=str(root / 'claude'),
                           CODEX_HOME=str(root / 'codex'), XDG_DATA_HOME=str(root / 'data'))
                code = '''
import os, sys
sys.argv[0] = sys.argv[2]
sys.path.insert(0, sys.argv[1])
saved = dict(os.environ)
import suite_harness
suite_harness.mkdtemp(prefix='pctl-manual-probe-')
import json
keys = ('HOME', 'CLAUDE_CONFIG_DIR', 'CODEX_HOME', 'XDG_DATA_HOME')
assert {k:os.environ[k] for k in keys} == {k:saved[k] for k in keys}
assert set(suite_harness.REAL_STORE_SUITES) == {'real_delivery_check.py', 'real_cleanup_hold_check.py', 'claude_prompt_delivery.py', 'claude_firstprompt_real.py', 'page_live_tailnet.py', 'harness_names_real.py', 'app_zoom_real.py', 'remote_tui_measure.py', 'herdr_msg_real.py', 'herdr_restore_real.py', 'poh_real.py', 'coexist_real.py', 'router_real.py'}
print(json.dumps(dict(unchanged=True)))
'''
                q = subprocess.run([sys.executable, '-c', code,
                                    str(pathlib.Path(__file__).resolve().parent), name],
                                   env=env, text=True, capture_output=True, timeout=15)
                self.assertEqual(q.returncode, 0, q.stdout + q.stderr)
                self.assertTrue(json.loads(q.stdout)['unchanged'])

    def test_javascript_import_and_killed_suite_hide_and_remove_stores(self):
        root = pathlib.Path(mkdtemp(prefix='pctl-js-env-', dir=os.path.realpath('/tmp')))
        module = pathlib.Path(__file__).with_name('browser_chrome.mjs').resolve().as_uri()
        code = '''
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
const saved=process.env.HOME;
await import(process.argv[1]);
const env={...process.env},home=env.HOME;
assert.notEqual(home,saved);
for(const key of ['XDG_CONFIG_HOME','XDG_CACHE_HOME','XDG_DATA_HOME','XDG_STATE_HOME','CODEX_HOME','CLAUDE_CONFIG_DIR'])assert(!path.relative(home,env[key]).startsWith('..'),key);
assert(!Object.keys(env).some(k=>k.startsWith('OPENCODE_')));
assert.equal(env.PCTL_MOBILE_QUICK,'1');
const ready=process.argv[2];fs.writeFileSync(ready+'.new',home);fs.renameSync(ready+'.new',ready);
if(process.argv[3]==='kill')setInterval(()=>{},1000);
'''
        for mode in ('exit', 'kill'):
            with self.subTest(mode=mode):
                ready = root / mode
                account = root / 'account'
                env = dict(os.environ, HOME=str(account), CLAUDE_CONFIG_DIR=str(account / 'claude'),
                           CODEX_HOME=str(account / 'codex'), XDG_DATA_HOME=str(account / 'data'),
                           XDG_CACHE_HOME=str(account / 'cache'), XDG_STATE_HOME=str(account / 'state'),
                           OPENCODE_CONFIG=str(account / 'opencode.json'), OPENCODE_CONFIG_CONTENT='{}',
                           PCTL_MOBILE_QUICK='1')
                child = Popen(['node', '--input-type=module', '--eval', code, module, str(ready), mode], env=env)
                try:
                    end = time.monotonic() + 10
                    while not ready.exists() and child.poll() is None and time.monotonic() < end:
                        time.sleep(.02)
                    self.assertTrue(ready.exists(), 'JavaScript import did not isolate its environment')
                    home = pathlib.Path(ready.read_text())
                    if mode == 'kill':
                        child.kill()
                    child.wait(timeout=15)
                    end = time.monotonic() + 15
                    while home.parent.exists() and time.monotonic() < end:
                        time.sleep(.02)
                    self.assertFalse(home.parent.exists(), 'JavaScript private home survived its owner')
                finally:
                    if child.poll() is None:
                        child.kill()
                    child.wait(timeout=15)


if __name__ == '__main__':
    unittest.main()
