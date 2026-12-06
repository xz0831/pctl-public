"""Keep long fixed sleeps out of the Python suites unless their timing is intentional."""
import ast
import io
import json
import os
import operator
import pathlib
import subprocess
import sys
import tempfile
import threading
import tokenize
import unittest
from unittest.mock import patch
from types import SimpleNamespace
from suite_harness import remains, wait_for, wait_for_focus, wait_stable


def literal_seconds(node):
    if isinstance(node, ast.Constant) and isinstance(node.value, (int, float)):
        return node.value
    if isinstance(node, ast.UnaryOp) and isinstance(node.op, (ast.UAdd, ast.USub)):
        value = literal_seconds(node.operand)
        return None if value is None else value * (-1 if isinstance(node.op, ast.USub) else 1)
    operators = {ast.Add: operator.add, ast.Sub: operator.sub, ast.Mult: operator.mul, ast.Div: operator.truediv}
    if isinstance(node, ast.BinOp) and type(node.op) in operators:
        left, right = literal_seconds(node.left), literal_seconds(node.right)
        if left is not None and right is not None:
            try: return operators[type(node.op)](left, right)
            except ZeroDivisionError: pass
    return None


def fixed_sleeps(source):
    tree = ast.parse(source)
    modules, functions = {'time'}, set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            modules.update(n.asname or n.name for n in node.names if n.name == 'time')
        elif isinstance(node, ast.ImportFrom) and node.module == 'time':
            functions.update(n.asname or n.name for n in node.names if n.name == 'sleep')
    lines = source.splitlines()
    comments = {token.start[0]: token.string for token in tokenize.generate_tokens(io.StringIO(source).readline)
                if token.type == tokenize.COMMENT}
    found = []
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        fn = node.func
        sleep = (isinstance(fn, ast.Attribute) and fn.attr == 'sleep' and isinstance(fn.value, ast.Name)
                 and fn.value.id in modules) or (isinstance(fn, ast.Name) and fn.id in functions)
        value = literal_seconds(node.args[0]) if node.args else None
        indirect = any(k.arg in ('pause', 'step') and (literal_seconds(k.value) or 0) >= 1 for k in node.keywords)
        if not indirect and (not sleep or value is None or value < 1):
            continue
        nearby = [comments.get(node.lineno, ''), comments.get(node.end_lineno, '')]
        if node.lineno > 1:
            previous = lines[node.lineno - 2].strip()
            if previous.startswith('# wait:'):
                nearby.append(previous)
        if not any(comment.startswith('# wait:') and comment[len('# wait:'):].strip() for comment in nearby):
            found.append(node.lineno)
    return sorted(found)


class SuiteWaits(unittest.TestCase):
    def test_pilotrun_settlement_rejects_a_late_successful_poll(self):
        source = pathlib.Path(__file__).with_name('pilotrun_integration.py')
        run = next(n for n in ast.parse(source.read_text()).body if isinstance(n, ast.FunctionDef) and n.name == 'run_case')
        settled = next(n for n in run.body if isinstance(n, ast.FunctionDef) and n.name == 'settled')
        clock = [0.0]
        def cli(*args, **kwargs):
            clock[0] += 20
            return {'record': {'turns': [{'n': 1, 'ended': 1}]}}
        namespace = dict(cli=cli, time=SimpleNamespace(monotonic=lambda: clock[0]),
                         suite_harness=SimpleNamespace(wait_for=wait_for))
        exec(compile(ast.Module(body=[settled], type_ignores=[]), str(source), 'exec'), namespace)
        with self.assertRaises(AssertionError):
            namespace['settled']('fixture-task', seconds=13)

    def test_pilotrun_cancel_request_is_inside_the_completion_budget(self):
        source = pathlib.Path(__file__).with_name('pilotrun_integration.py')
        run = next(n for n in ast.parse(source.read_text()).body if isinstance(n, ast.FunctionDef) and n.name == 'run_case')
        functions = [n for n in run.body if isinstance(n, ast.FunctionDef) and n.name in ('settled', 'complete_stop')]
        clock = [0.0]
        def cli(*args, **kwargs):
            if args[:2] == ('task', 'cancel'):
                clock[0] += 13.4
                return {}
            return {'record': {'turns': [{'n': 1, 'ended': 1}]}}
        namespace = dict(cli=cli, time=SimpleNamespace(monotonic=lambda: clock[0]),
                         stop_bound=lambda seconds: seconds+12, suite_harness=SimpleNamespace(wait_for=wait_for))
        exec(compile(ast.Module(body=functions, type_ignores=[]), str(source), 'exec'), namespace)
        with self.assertRaisesRegex(AssertionError, 'completion budget'):
            namespace['complete_stop']('fixture-task', 'cancel', started=0)

    def test_sidebar_wait_uses_coordinates_from_the_ready_capture(self):
        source = pathlib.Path(__file__).with_name('app_integration.py')
        tree = ast.parse(source.read_text())
        helpers = [node for node in tree.body if isinstance(node, ast.FunctionDef)
                   and node.name in ('side', 'side_wait')]
        ready = [' PROJECTS', '   ● a-main ↑ ★']
        reads = iter((ready, [], ready))
        namespace = {'lines': lambda: next(reads), 'screen': lambda: '\n'.join(ready),
                     'until': lambda condition, seconds: condition(), 'wait_for': wait_for}
        exec(compile(ast.Module(body=helpers, type_ignores=[]), str(source), 'exec'), namespace)
        self.assertEqual(namespace['side_wait']('a-main'), (6, 2))
        self.assertEqual(next(reads), [], 'successful readiness must not recapture the terminal')
        for other in (['status a-main'], [' ' * 27 + 'a-main'], []):
            namespace['lines'] = lambda: other
            with self.assertRaises(AssertionError):
                namespace['side']('a-main')
        later = iter(([], [' PROJECTS', ' Memory', '   ● a-main']))
        namespace['lines'] = lambda: next(later)
        self.assertEqual(namespace['side_wait']('a-main', .2), (6, 3))

    def test_silent_harness_readiness_includes_the_apps_name_acknowledgement(self):
        import human_journeys_cases as cases
        named = iter((False, True, True))
        app = SimpleNamespace(side_wait=lambda *args: True, click_text=lambda *args, **kwargs: None,
                              status=lambda: 'alpha-bash1', sidebar_width=lambda: 20,
                              type=lambda text: None, key=lambda key: None, wait=lambda *args, **kwargs: True,
                              has=lambda *args, **kwargs: next(named, True), gone=lambda *args, **kwargs: True)
        with tempfile.TemporaryDirectory() as root:
            world = SimpleNamespace(root=pathlib.Path(root), bin=pathlib.Path(root) / 'bin', env={'PATH': ''},
                                    folder=lambda name: pathlib.Path(root) / name,
                                    cli=lambda *args, **kwargs: '❯', session=lambda name: {'foreground': 'claude'})
            with patch.object(cases, 'one_main', return_value=app), patch.object(cases, 'expect', side_effect=lambda value, message, *args: self.assertTrue(value, message)):
                cases.d15(world)

    def test_terminal_reads_stay_text_even_when_their_first_character_is_a_bracket(self):
        import human_journeys_integration as journeys
        world = SimpleNamespace(B='/fixture/pctl', state=pathlib.Path('/fixture/state'), T='/fixture/tmux', env={})
        reply = SimpleNamespace(returncode=0, stdout='{"name":"fixture"}', stderr='')
        with patch.object(journeys.subprocess, 'run', return_value=reply):
            self.assertEqual(journeys.World.cli(world, 'session', 'get', 'fixture'), {'name': 'fixture'})
            for text in ('[pasted synthetic input]', '["terminal text"]', '{terminal text}'):
                reply.stdout = text
                self.assertEqual(journeys.World.cli(world, 'session', 'read', 'fixture'), text)
            reply.stdout = '{invalid structured response'
            with self.assertRaises(json.JSONDecodeError):
                journeys.World.cli(world, 'session', 'get', 'fixture')

    def test_focus_wait_rejects_a_live_pid_from_a_stale_generation(self):
        pid = str(os.getpid())
        if sys.platform == 'darwin':
            start = subprocess.check_output(['ps', '-o', 'lstart=', '-p', pid],
                                            env=dict(os.environ, LC_ALL='C'), text=True).strip()
        else:
            start = pathlib.Path('/proc/self/stat').read_text().rsplit(')', 1)[1].split()[19]
        with tempfile.TemporaryDirectory() as root:
            state = pathlib.Path(root)
            (state / 'viewers').mkdir()
            path = state / 'viewers/viewer.json'
            path.write_text(json.dumps(dict(pid=pid, start='stale-generation', cell='fixture')))
            published = threading.Event()
            def publish():
                temporary = path.with_suffix('.new')
                temporary.write_text(json.dumps(dict(pid=pid, start=start, cell='fixture')))
                published.set()
                temporary.replace(path)
            timer = threading.Timer(.15, publish)
            timer.start()
            try:
                wait_for_focus(state, 'fixture')
                self.assertTrue(published.is_set(), 'accepted a PID before its generation matched')
                wait_for_focus(state, 'fixture')
            finally:
                timer.join()

    def test_resize_journey_waits_for_the_app_not_a_cropped_capture(self):
        import human_journeys_cases as cases
        state = dict(columns=120, narrow_seen=False, probes=0)
        def resize(columns, rows):
            if columns == 120:
                self.assertTrue(state['narrow_seen'], 'widened before the app processed its narrow layout')
            state['columns'] = columns
        app = SimpleNamespace(resize=resize, lines=lambda: ['x' * state['columns']],
                              has=lambda *args, **kwargs: True, alive=lambda: True)
        world = SimpleNamespace(T='/fixture/tmux', state=pathlib.Path('/fixture/state'), env={},
                                tabs=lambda: {'workers': ['w-a', 'w-b']}, session=lambda name: {'pane': name})
        def pane_width(*args, **kwargs):
            state['probes'] += 1
            if state['columns'] == 50 and state['probes'] > 1:
                state['narrow_seen'] = True
                return '12'
            return '46'
        with patch.object(cases, 'pair', return_value=app), patch.object(cases.subprocess, 'check_output', side_effect=pane_width):
            cases.m03(world)
        self.assertTrue(state['narrow_seen'])

    def test_wait_returns_observed_value_and_names_a_timeout(self):
        values = iter([False, 'ready'])
        self.assertEqual(wait_for(lambda: next(values), .2, 'fixture ready'), 'ready')
        with self.assertRaisesRegex(AssertionError, 'waiting for fixture ready'):
            wait_for(lambda: False, .01, 'fixture ready')

    def test_stability_checks_the_whole_window(self):
        values = iter([True, False])
        with self.assertRaisesRegex(AssertionError, 'observing unchanged fixture'):
            remains(lambda: next(values), .1, 'unchanged fixture')

    def test_wait_stable_returns_the_last_observed_state(self):
        values = iter([1, 2, 2, 2])
        self.assertEqual(wait_stable(lambda: next(values, 2), .01, .2, 'settled fixture'), 2)

    def test_sleep_lint(self):
        failures = [f'{p.name}:{line}: wait for a condition, or explain timing with # wait:'
                    for p in pathlib.Path(__file__).parent.rglob('*.py')
                    for line in fixed_sleeps(p.read_text())]
        self.assertEqual(failures, [], '\n'.join(failures))

    def test_aliases_and_explicit_timing_reason(self):
        self.assertEqual(fixed_sleeps('import time as t\nfrom time import sleep as pause\nt.sleep(2)\npause(1)\n'), [3, 4])
        self.assertEqual(fixed_sleeps('import time\ntime.sleep(.1)\ntime.sleep(2) # wait: fixture must outlive the request\n'), [])
        self.assertEqual(fixed_sleeps('import time\ntime.sleep(2) # wait:\n'), [2])
        self.assertEqual(fixed_sleeps("app.paste('large paste', pause=1.5)\n"), [1])
        self.assertEqual(fixed_sleeps('import time\ntime.sleep(1 + 1)\ntime.sleep(+2)\ntime.sleep(2 / 4)\n'), [2, 3])
        self.assertEqual(fixed_sleeps("import time\ntime.sleep(2); label = '# wait: this is a string'\n"), [2])
        self.assertEqual(fixed_sleeps('import time\ntime.sleep(\n2\n) # wait: fixture deadline\n'), [])


if __name__ == '__main__':
    unittest.main()
