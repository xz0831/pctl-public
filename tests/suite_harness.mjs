// The same detached pipe watcher owns Python and Node suites' private tmux/web resources.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {spawn, execFileSync} from 'node:child_process';
import {fileURLToPath} from 'node:url';

export function suiteCleanup(root, tmux) {
  process.env.TESTING_PCTL = '1';
  for (const key of Object.keys(process.env)) if (/^(PCTL_|HERDR_|MSG_HERDR_|TMUX|MDV_|XDG_|CODEX_|CLAUDE_|OPENCODE_|SSH_)/.test(key)) delete process.env[key];
  return ownRoot(root, tmux);
}

export function ownRoot(root, tmux, remove = false) {
  const watcher = spawn('python3', [fileURLToPath(new URL('./suite_harness.py', import.meta.url)), '0'],
    {detached: true, stdio: ['pipe', 'ignore', 'inherit']});
  const exited = new Promise((resolve, reject) => {
    watcher.once('error', reject);
    watcher.once('exit', (code, signal) => code === 0 ? resolve() : reject(Error(`suite cleanup watcher exited ${code ?? signal}`)));
  });
  // Normal finally waits below; abrupt exits close the only writer, including SIGKILL.
  watcher.unref(); watcher.stdin.unref();
  process.once('exit', () => watcher.stdin.destroy());
  const add = resource => watcher.stdin.write(JSON.stringify(resource) + '\n');
  add({root, tmux, remove});
  let finishing;
  return {
    spawn(command, args, options = {}) {
      const stdio = Array.isArray(options.stdio) ? [...options.stdio] : Array(3).fill(options.stdio || 'pipe');
      const write = stdio.length, error = write + 1;
      const child = spawn('python3', [fileURLToPath(new URL('./suite_harness.py', import.meta.url)),
        '--child', String(write), String(error), command, ...args],
        {...options, detached: true, stdio: [...stdio, watcher.stdin, 'pipe']});
      let failure = '';
      child.stdio[error].on('data', chunk => { failure += chunk; });
      child.stdio[error].on('end', () => {
        if (failure) {
          const saved = JSON.parse(failure);
          child.emit('error', Object.assign(Error(saved.message), {code: saved.code, path: saved.filename}));
        }
      });
      return child;
    },
    finish() {
      if (!finishing) finishing = (async () => {
        watcher.stdin.end();
        let timer;
        try {
          await Promise.race([exited, new Promise((_, reject) => {
            timer = setTimeout(() => reject(Error('suite cleanup timed out after 30s')), 30000);
          })]);
        } finally { clearTimeout(timer); }
      })();
      return finishing;
    },
  };
}

// The folder a suite that calls `runInSession` keeps its state in: `runInSession` only acts on
// state under /tmp. TMPDIR when it is there (browser_chrome_cleanup.mjs sets one per run and
// looks for the suite's Chrome in it), else /tmp (macOS's own TMPDIR is under /var/folders).
export function sessionTmp() {
  const tmp = fs.realpathSync('/tmp');
  let own; try { own = fs.realpathSync(os.tmpdir()); } catch { return tmp; }
  return own === tmp || own.startsWith(tmp + path.sep) ? own : tmp;
}

export function runInSession(argv, env) {
  return execFileSync('python3', [fileURLToPath(new URL('./suite_harness.py', import.meta.url)), '--run-in-session'],
    {input: JSON.stringify({argv, env}), encoding: 'utf8'});
}
