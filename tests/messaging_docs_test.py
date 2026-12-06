#!/usr/bin/env python3
"""Keep session messaging guidance consistent across shipped entry points."""
import suite_harness
import argparse
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parent.parent
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--bin', help='also check the compiled pctl help msg output')
args = parser.parse_args()
failures = []


def check(name, condition):
    print(('PASS ' if condition else 'FAIL ') + name)
    if not condition:
        failures.append(name)


guide = (ROOT / 'SKILL.md').read_text()
quick = (ROOT / 'packaging/QUICKSTART.md').read_text()
topic = (ROOT / 'help/msg.md').read_text()
if args.bin:
    result = subprocess.run([str(Path(args.bin).resolve()), 'help', 'msg'],
                            text=True, capture_output=True, check=True)
    topic = result.stdout
for name, text in [('SKILL.md', guide), ('QUICKSTART.md', quick), ('help msg', topic)]:
    check(name + ' names default session messaging across projects',
          'msg <name>' in text and 'pctl tell' not in text and 'across projects' in text)
    check(name + ' does not advertise the removed role mailbox',
          'role mailbox' not in text)
check('help distinguishes notice from model reading',
      'notice' in topic and 'model read' in topic)
check('manual binary copy explains missing msg link and guide',
      'does not install the msg link or guide' in quick)
check('ambiguous agent-to-agent heading is gone', '## Agent to agent ' not in quick)
check('guidance keeps existing context budgets',
      len(guide.encode()) <= 1843 and len(topic.encode()) <= 1350)
raise SystemExit(bool(failures))
