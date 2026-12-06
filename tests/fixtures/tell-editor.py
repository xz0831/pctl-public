#!/usr/bin/env python3
import os,sys,tty,json,pathlib,textwrap,select,subprocess,time
r=pathlib.Path(sys.argv[1] if len(sys.argv)>1 else os.environ['EDITOR_DIR']); phase=''; tty.setraw(0); draft=''; escape=''; pasting=False; started=False; swallow=0
def draw():
 t=r/f'draft.{os.getpid()}.tmp'; t.write_text(draft); t.replace(r/'draft')  # per process: two editors may share a folder
 if not draft and (r/'hold-empty-screen').exists() and not (r/'release-empty-screen').exists():
  (r/'empty-screen-held').touch(); return
 if draft and (r/'defer-screen').exists() and not (r/'release-screen').exists():
  (r/'screen-deferred').touch(); return
 config=json.loads((r/'editor.json').read_text()) if (r/'editor.json').exists() else {}
 if config.get('hermes'):
  rows=textwrap.wrap(draft,width=max(10,os.get_terminal_size(0).columns-4),drop_whitespace=False)
  bar='─ working · 1s │ private model │ 1 session' if phase=='working' else '─ ready │ private model │ 1 session'
  text='Ctrl+C to interrupt…' if phase=='working' else '\r\n  '.join(rows)
  sys.stdout.write('\x1b[?2004h\x1b[2J\x1b[H'+bar+'\r\n❯ '+text);sys.stdout.flush();return
 if config.get('kimi'):
  status={'working':'🌒 · Tip: private fixture','blocked':'↑/↓ select · 1/2/3/4 choose · ↵ confirm'}.get(phase,'')
  if phase=='blocked':
   sys.stdout.write('\x1b[2J\x1b[H'+status+'\r\n'); sys.stdout.flush(); return
  rows=[row for line in draft.split('\n') for row in
        (textwrap.wrap(line,width=max(1,os.get_terminal_size(0).columns-6),drop_whitespace=False) or [''])]
  text='│ > '+rows[0]+' │\r\n'+''.join('│   '+x+' │\r\n' for x in rows[1:])
  sys.stdout.write('\x1b[2J\x1b[H'+status+'\r\n╭──────────────────────────╮\r\n'+text+'╰──────────────────────────╯\r\nmodel  context: 0%\r\n'); sys.stdout.flush(); return
 if phase=='blocked':
  sys.stdout.write('\x1b[2J\x1b[H'+config.get('dialog_history','')+'Do you want to proceed?\r\n❯ 1. Yes\r\n  2. No\r\nEnter to confirm · Esc to cancel\r\n'); sys.stdout.flush(); return
 # Rows stay inside the box: OpenCode's prefix "  ┃  " is 5 columns, the others' 2.
 # Claude Code draws a paste composed (decomposed Hangul as one syllable).
 shown=__import__('unicodedata').normalize('NFC',draft) if config.get('nfc') else draft
 rows=textwrap.wrap(shown,width=max(10,os.get_terminal_size(0).columns-(5 if config.get('opencode_footer') else 4)),drop_whitespace=False)
 if draft and config.get('claude_badge') and len(draft)>180: rows=['[Pasted text #1 +'+str(draft.count('\n'))+' lines]']
 # Claude Code's capped box: only the last rows show, the marker on the first visible one.
 if config.get('claude_cap'): rows=rows[-config['claude_cap']:]
 # Codex 0.164's box: a taller draft shows its last rows, `↑` ending the first visible one.
 if config.get('codex_cap') and len(rows)>config['codex_cap']: rows=rows[-config['codex_cap']:]; rows[0]=rows[0].rstrip()+'↑'
 if config.get('opencode_footer'):
  # OpenCode 2.0.32: a bar box, the agent/model footer, and a blank bar row under a long footer.
  text=['  ┃  '+x for x in rows] if draft else ['  ┃  \x1b[38;5;8mAsk anything… "Fix a TODO"\x1b[39m']
  sys.stdout.write('\x1b[2J\x1b[H'+'\r\n'.join(['  ┃',*text,'  ┃','  ┃  '+config['opencode_footer'],'  ┃','  ╹▀▀▀▀▀▀▀▀▀▀']+([config.get('working_footer','   esc interrupt')] if phase=='working' else []))); sys.stdout.flush(); return
 prompt='' if draft and (r/'hide-composer').exists() else config.get('prompt','❯ ')
 if phase=='working':prompt=config.get('busy_prompt',prompt)
 if config.get('dim') and draft: prompt+='\x1b[2m'
 if not draft and phase=='working' and config.get('claude_queued'):
  rows=[config.get('claude_hint','Press up to edit queued messages')]
  if config.get('claude_color'): prompt='\x1b[38;5;246m❯ \x1b[2m\x1b[39m'; rows[0]+='\x1b[0m'
 queued='❯ submitted fixture message\r\n  ctrl+x ctrl+s to send now\r\n\r\n' if phase=='working' and config.get('claude_queued') else ''
 notice='\x1b[38;5;114m✔ Update installed · Restart to update\x1b[39m\r\n────────────────────\r\n' if config.get('claude_update') else ''
 if config.get('claude_title'): notice+='──── synthetic title ────\r\n'
 if config.get('claude_wait'): notice='✻ Waiting for 1 background agent to finish\r\n'+notice
 footer='\x1b[0m\r\n  GPT-6.1-Sol ultra · Context 25% used\r\n  ← for agents · ? for shortcuts' if config.get('codex') else ''
 dialog='\r\nDo you want to proceed?\r\n  1. Allow once\r\n  2. Reject\r\nEnter to confirm · Esc to cancel' if draft and (r/'block-after-paste').exists() else ''
 # Codex's status row stands right over its box; the others' working line goes under the rule.
 status='• Working (1s • esc to interrupt)\r\n' if phase=='working' and config.get('codex') else ''
 below=config.get('working_below','esc to interrupt\r\n') if phase=='working' and not config.get('codex') else ''
 sys.stdout.write(('\x1b[?2004h' if config.get('claude_badge') else '')+'\x1b[2J\x1b[H'+('────────────────────\r\n' if config.get('boxed') else '')+queued+notice+status+prompt+'\r\n  '.join(rows)+footer+'\r\n────────────────────\r\n'+below+dialog); sys.stdout.flush()
def hook(event,prompt=None,stale=False):
 data={'hook_event_name':event,'session_id':os.environ['NAMES_CONVERSATION']}
 if prompt is not None:data['prompt']=prompt
 if event=='Stop':data.update(stop_hook_active=False,background_tasks=[],session_crons=[])
 env=dict(os.environ)
 if stale:env['PCTL_RUN_ID']='old-run'
 q=subprocess.run([env['TEST_PCTL_BIN'],'session','hook','--refresh-observe'],env=env,input=json.dumps(data),text=True,capture_output=True,timeout=30)
 assert q.returncode==0,(q.stdout,q.stderr)
if (json.loads((r/'editor.json').read_text()) if (r/'editor.json').exists() else {}).get('turn_hooks'):hook('SessionStart')
calls=None
if os.environ.get('TESTING_PCTL')=='1' and os.environ.get('PCTL_STATE') and os.environ.get('PCTL_RUN_ID'):
 calls=pathlib.Path(os.environ['PCTL_STATE'])/'test-callers'/os.environ['PCTL_RUN_ID']; calls.mkdir(parents=True,exist_ok=True)
 __import__('atexit').register(calls.rmdir)
redraw_ms=(json.loads((r/'editor.json').read_text()) if (r/'editor.json').exists() else {}).get('redraw_ms')
redraw_at=time.monotonic()
draw()
while True:
 if (r/'exit-editor').exists(): sys.exit(0)
 if calls is not None:
  for request in calls.iterdir():
   subprocess.run([sys.executable,str(request.resolve())],check=True); request.unlink()
 current=(r/'phase').read_text() if (r/'phase').exists() else ''
 if current!=phase: phase=current; draw()
 if (r/'release-screen').exists() and (r/'screen-deferred').exists():
  (r/'screen-deferred').rename(r/'screen-released'); draw()
 if (r/'release-empty-screen').exists() and (r/'empty-screen-held').exists():
  (r/'empty-screen-held').rename(r/'empty-screen-released'); draw()
 if redraw_ms and time.monotonic()>=redraw_at:
  sys.stdout.write('\x1b[?25h');sys.stdout.flush();redraw_at=time.monotonic()+redraw_ms/1000
 if not select.select([0],[],[],.02)[0]: continue
 data=os.read(0,4096)
 if (r/'record-input').exists():
  with (r/'received.jsonl').open('a') as f:f.write(json.dumps({'phase':phase,'hex':data.hex()})+'\n')
 if phase=='blocked' and (r/'eat-dialog-input').exists():
  (r/'dialog-ate-input').touch(); continue
 chunk=data.decode(errors='replace')
 for c in chunk:
  if escape:
   escape+=c
   if len(escape)>=3 and '@'<=c<='~':
    if escape=='\x1b[200~': pasting=True
    elif escape=='\x1b[201~': pasting=False
    elif escape in ('\x1b[A','\x1bOA'):
     recalled=(json.loads((r/'editor.json').read_text()) if (r/'editor.json').exists() else {}).get('up_recall')
     if recalled is not None: draft=recalled
    escape=''
   continue
  if c=='\x1b': escape=c; continue
  if c=='\x04' and not draft: sys.exit(0)  # Ctrl-D on an empty box quits, as a person quits a harness
  if c=='\x15': draft=''; started=False
  elif c in ('\r','\n') and pasting: draft+='\n'
  elif c in ('\r','\n'):
   if (r/'ignore-enter').exists(): (r/'enter-ignored').touch(); draw(); continue
   config=json.loads((r/'editor.json').read_text()) if (r/'editor.json').exists() else {}
   if config.get('turn_hooks') and not draft.startswith('/rename '):
    hook('UserPromptSubmit',draft)
    hook('Stop',stale=config.get('stale_stop',False))
   with (r/'input-consumed.jsonl').open('a') as f: f.write(json.dumps(dict(pid=os.getpid(),text=draft,runtime='herdr' if os.environ.get('HERDR_PANE_ID') else 'tmux'))+'\n')
   with (r/'submitted').open('a') as f: f.write(json.dumps(draft)+'\n')
   draft=''; started=False
   if config.get('hermes'): (r/'phase').write_text('working')
  elif c=='\x1d' and (r/'receipt-enabled').exists():
   sequence=json.loads((r/'receipt.json').read_text()).get('sequence',0)+1 if (r/'receipt.json').exists() else 1
   receipt={'draft':draft,'at_ns':__import__('time').time_ns(),'sequence':sequence}
   (r/'receipt.tmp').write_text(json.dumps(receipt));(r/'receipt.tmp').replace(r/'receipt.json')
  elif c=='\x7f':
   draft=draft[:-1]
   if not draft: started=False
  else:
   if not started:
    started=True
    with (r/'pastes').open('a') as f: f.write('start\n')
    f=r/'swallow.json'
    if f.exists():
     counts=json.loads(f.read_text()); swallow=counts.pop(0) if counts else 0; f.write_text(json.dumps(counts))
   if swallow: swallow-=1
   else: draft+=c
 late=(json.loads((r/'editor.json').read_text()) if (r/'editor.json').exists() else {}).get('late_ms')
 if late and len(chunk)>1: __import__('time').sleep(late/1000)  # a loaded host draws a paste (not a lone key) late
 draw()
