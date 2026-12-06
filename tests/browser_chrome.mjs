// Private Chrome for the browser tests, closed however the test ends: its own end or a failed
// assertion (the test's `finally`), an uncaught exception or SIGINT/SIGTERM/SIGHUP (the exit
// handler), or a SIGKILL of the test (a watchdog that outlives it).
import fs from 'node:fs';
import path from 'node:path';
import {spawn} from 'node:child_process';
import {ownRoot} from './suite_harness.mjs';

// Every pctl a browser test starts runs in test mode: no config in the real home, no real browser.
// Imports run before the test's own code, so its environment copy keeps it (no PCTL_ prefix).
process.env.TESTING_PCTL = '1';

const privateRoot = fs.mkdtempSync(path.join(fs.realpathSync('/tmp'), 'pctl-browser-env-'));
const stores = ownRoot(privateRoot, 'tmux', true);
const home = path.join(privateRoot, 'home');
for (const directory of ['', '.config', '.cache', '.local/share', '.local/state', '.Trash']) {
  fs.mkdirSync(path.join(home, directory), {recursive: true, mode: 0o700});
}
for (const key of Object.keys(process.env)) {
  if (/^(XDG_|CODEX_|CLAUDE_|OPENCODE_)/.test(key) || key === 'CLAUDECODE') delete process.env[key];
}
Object.assign(process.env, {HOME: home, XDG_CONFIG_HOME: path.join(home, '.config'),
  XDG_CACHE_HOME: path.join(home, '.cache'), XDG_DATA_HOME: path.join(home, '.local/share'),
  XDG_STATE_HOME: path.join(home, '.local/state'), CODEX_HOME: path.join(home, '.codex'),
  CLAUDE_CONFIG_DIR: path.join(home, '.claude')});
process.once('beforeExit', () => stores.finish().catch(error => {
  console.error(error); process.exitCode = 1;
}));

// True once Chrome has written the whole DevToolsActivePort file (the port line, then the browser path). The file
// exists before it is complete, so waiting for existence alone can read an empty or half-written port.
export function chromePortReady(file) {
  try { return /^\d+\n/.test(fs.readFileSync(file, 'utf8')); } catch { return false; }
}

export function startChrome(bin, profile, log, appUrl) {
  const executable = fs.realpathSync(bin);
  if (/\/Google Chrome\.app\//.test(executable) || path.basename(executable) === 'Google Chrome') {
    throw new Error('Browser suites require Chrome for Testing; the personal Google Chrome must not be launched');
  }
  // Its own process group, so its renderer and GPU helpers go with it.
  const chrome = spawn(executable, [appUrl ? '--app=' + appUrl : '--headless=new', '--disable-gpu', '--no-first-run', '--no-default-browser-check',
    '--use-mock-keychain', '--password-store=basic', '--disable-background-networking', '--remote-debugging-port=0', '--user-data-dir=' + profile, 'about:blank'],
  {stdio: ['ignore', 'ignore', fs.openSync(log, 'w')], detached: true});
  if (!chrome.pid) return chrome;
  const group = chrome.pid;
  spawn('/bin/sh', ['-c', 'while kill -0 "$1" 2>/dev/null; do sleep 0.5; done; kill -9 -"$2" 2>/dev/null', 'chrome-watchdog',
    String(process.pid), String(group)], {stdio: 'ignore', detached: true}).unref();
  process.on('exit', () => { try { process.kill(-group, 'SIGKILL'); } catch { /* already gone */ } });
  for (const [signal, code] of [['SIGINT', 130], ['SIGTERM', 143], ['SIGHUP', 129]]) process.once(signal, () => process.exit(code));
  return chrome;
}
