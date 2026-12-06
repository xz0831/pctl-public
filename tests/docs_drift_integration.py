#!/usr/bin/env python3
"""Compare the shipped CLI reference with real --help, without starting a server.

Run with --bin target/debug/pctl --report test-results/docs_drift.json.
Existing help budgets come from context_budget_integration.py, without importing its suite.
Previously uncapped command helps use the root help budget. No budget is increased here.
"""
import argparse
import suite_harness
import ast
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent.parent
FLAGS = re.compile(r"(?<![\w-])(?:--[a-z][a-z0-9-]*|-[A-Za-z])\b")
# Internal transport options are deliberately hidden by clap, but explained in the reference.
HIDDEN = {"msg": {"--from-line"}, "view": {"--remote"}}
BEFORE_PARSER = {"--machine", "--host"}
# Reference text that starts with pctl but is not a command line, by its exact text from "pctl".
NOT_COMMANDS = {
    "pctl tell",  # one-release removal pointer, never an executable example
    "pctl help", "pctl help <topic>", "pctl <command> --help",  # topics and the help pattern, not a command tree
    "pctl __pdf-render", "pctl __pdf-text",  # hidden child-process entry points
    "pctl updated", "pctl was updated", "pctl <commit>", "pctl · sent …, delivered …]",  # quoted status text
}


def options(help_text):
    names = set()
    for line in help_text.split("Options:\n", 1)[-1].splitlines():
        if re.match(r"^\s+(?:--[a-z]|-[A-Za-z](?:,|\s|$))", line):
            names.update(FLAGS.findall(line.lstrip().split("  ", 1)[0]))
    return names


def global_options(text):
    return set(FLAGS.findall("\n".join(re.findall(r"^Every row also accepts (.+)$", text, re.M))))


def documented_options(text, commands):
    """The table is complete; executable examples also cannot name nonexistent flags.

    An example that resolves to no command (a typo, an unknown option before it) is returned,
    so the guard fails on it instead of skipping it."""
    documented = {}
    shared = global_options(text)
    for path, names in re.findall(r"^\| `pctl([^`]*)` \| ([^|]+) \|$", text, re.M):
        path = path.strip()
        assert path not in documented, f"duplicate option row: pctl {path}"
        documented[path] = set(FLAGS.findall(names)) | shared
    examples, unresolved = {}, []
    fragments = re.findall(r"```(?:sh|bash)\n(.*?)```|(?<!`)`([^`\n]+)`(?!`)", text, re.S)
    for fenced, inline in fragments:
        for line in (fenced or inline).replace("\\\n", " ").splitlines():
            for match in re.finditer(r'(?:\bpctl|"\$PCTL_BIN")\s+(.+?)(?=\s*(?:;|·|\bpctl\s)|$)', line):
                tail = re.sub(r'''^(?:--(?:state|tmux|theme|machine|host)(?:=|\s+)(?:"[^"]*"|'[^']*'|\S+)\s+)*''', "", match[1])
                path = next((c for c in sorted(commands, key=len, reverse=True)
                             if c and (tail == c or tail.startswith(c + " "))), None)
                if path is not None:
                    names = set(FLAGS.findall(tail[len(path):].split(" -- ", 1)[0]))
                    examples.setdefault(path, set()).update(names - BEFORE_PARSER - HIDDEN.get(path, set()))
                elif "pctl " + match[1] not in NOT_COMMANDS:
                    unresolved.append("pctl " + match[1])
    return documented, examples, unresolved


def self_check():
    text = "Options:\n      --one <ONE>  Detail mentions --not-an-option\n  -h, --help  Help\n\nMore: --also-not-an-option\n"
    assert options(text) == {"--one", "--help", "-h"}
    assert options("Options:\n  -q  Quiet\n") == {"-q"}
    docs, examples, unresolved = documented_options(
        'Every row also accepts `--state`, `--tmux`, `--theme` and `--help` (`-h`).\n'
        '| `pctl alpha` | `--one` |\n'
        '`pctl --state STATE alpha --one x -- child --not-a-pctl-flag`\n'
        '```sh\npctl alpha child \\\n  --two y\n```\n', {"alpha", "alpha child"})
    assert docs == {"alpha": {"--state", "--tmux", "--theme", "--help", "-h", "--one"}}
    assert examples == {"alpha": {"--one"}, "alpha child": {"--two"}} and unresolved == []
    assert (100 * 10 <= 112 * 9) and not (101 * 10 <= 112 * 9)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", required=True)
    parser.add_argument("--tmux")
    parser.add_argument("--report", required=True)
    args = parser.parse_args()
    self_check()
    binary = str(Path(args.bin).resolve())
    constants = {}
    for node in ast.parse((ROOT / "tests/context_budget_integration.py").read_text()).body:
        if isinstance(node, ast.Assign) and isinstance(node.targets[0], ast.Name):
            if node.targets[0].id in {"CAPS", "TOPIC_CAP"}:
                constants[node.targets[0].id] = ast.literal_eval(node.value)
    caps = constants["CAPS"]
    failures, sizes, helps = [], {}, {}
    with tempfile.TemporaryDirectory(prefix="pctl-docs-") as directory:
        env = {k: v for k, v in os.environ.items() if not k.startswith(("PCTL_", "TMUX", "XDG_"))}
        env.update(HOME=directory, XDG_CONFIG_HOME=directory, PCTL_STANDALONE="1", NO_COLOR="1")

        def run(*command):
            prefix = [binary, "--state", directory + "/state"]
            if args.tmux:
                prefix += ["--tmux", str(Path(args.tmux).resolve())]
            result = subprocess.run([*prefix, *command],
                                    capture_output=True, text=True, env=env, timeout=10)
            # The hook converts even clap's successful --help exit to 1 (never block a hook).
            expected = 1 if command == ("session", "hook", "--help") else 0
            assert result.returncode == expected, (command, result)
            if command[-1:] == ("--help",):
                assert "Usage:" in result.stdout, (command, result.stdout)
            assert not result.stderr, (command, result.stderr)
            if command[0] == "help" or command[-1:] == ("--help",):
                agent = subprocess.run([*prefix, *command], capture_output=True, text=True,
                                       env={**env, "PCTL_AGENT_ID": "docs-test", "PCTL_RUN_ID": "docs-run"}, timeout=10)
                assert (agent.returncode, agent.stdout, agent.stderr) == (result.returncode, result.stdout, result.stderr), \
                    (command, "agent/person help differs", agent)
            return result.stdout

        def budget(label, text, cap):
            size = len(text.encode())
            sizes[label] = {"bytes": size, "budget": cap, "limit": cap * 9 // 10}
            if size * 10 > cap * 9:
                failures.append(f"{label}: {size} bytes > 90% of {cap} ({cap * 9 // 10})")

        def visit(path):
            text = run(*path, "--help")
            name = " ".join(path)
            helps[name] = options(text)
            label = "agent: pctl " + (name + " " if name else "") + "--help"
            budget(label, text, caps.get(label, caps["agent: pctl --help"]))
            if "Commands:\n" in text:
                section = text.split("Commands:\n", 1)[1].split("\nOptions:", 1)[0]
                for child in re.findall(r"^  ([a-z][a-z-]*)\s", section, re.M):
                    if child != "help":  # clap's generated help alias, not another command tree.
                        visit((*path, child))

        visit(())
        visit(("bridge",))  # The one internal parser command omitted from the root command list.
        index = run("help")
        budget("agent: pctl help", index, caps["agent: pctl help"])
        for topic in re.findall(r"^  ([a-z][a-z-]*)\s", index, re.M):
            budget("agent: pctl help " + topic, run("help", topic), constants["TOPIC_CAP"])
        budget("agent: SKILL.md (shipped)", (ROOT / "SKILL.md").read_text(), caps["agent: SKILL.md (shipped)"])
        assert all(label in sizes for label in caps if label.startswith("agent: pctl ")), "a capped help was not measured"
        project = Path(directory) / "project"
        project.mkdir()
        registered = json.loads(run("project", "add", "--name", "demo", "--root", str(project)))
        installed = json.loads(run("skill", "install", "--project", registered["id"], "--reference"))
        skill = Path(installed["skill_path"])
        for name in ("CLI.md", "SKILL.md"):
            if (skill.parent / name).read_bytes() != (ROOT / name).read_bytes():
                failures.append(f"shipped {name} differs from the checkout; rebuild the tested binary")

    reference_text = (ROOT / "CLI.md").read_text()
    documented, examples, unresolved = documented_options(reference_text, helps)
    failures += [f"example names no pctl command: `{example}`" for example in unresolved]
    shared = global_options(reference_text)
    actual_shared = set.intersection(*helps.values())
    if shared != actual_shared:
        failures.append(f"global options: help={sorted(actual_shared)}; CLI.md={sorted(shared)}")
    for path in sorted(helps.keys() | documented.keys()):
        actual = helps.get(path, set())
        reference = documented.get(path, examples.get(path, set()) | shared)
        if path not in documented:
            failures.append(f"pctl {path}: no complete option row in CLI.md")
        if path not in helps or actual != reference:
            failures.append(f"pctl {path}: help={sorted(actual)}; CLI.md={sorted(reference)}")
        extra = examples.get(path, set()) - actual
        if extra:
            failures.append(f"pctl {path}: example names nonexistent options {sorted(extra)}; help={sorted(actual)}")
    report = {"suite": "docs_drift", "commands": len(helps), "sizes": sizes,
              "results": [{"test": "option sets and 90% help headroom", "passed": not failures}],
              "failures": failures}
    Path(args.report).parent.mkdir(parents=True, exist_ok=True)
    Path(args.report).write_text(json.dumps(report, indent=2) + "\n")
    for failure in failures:
        print("FAIL", failure)
    assert not failures, f"{len(failures)} reference/help failures; see {args.report}"
    print(f"PASS {len(helps)} command option sets; {len(sizes)} help budgets at <=90%")


if __name__ == "__main__":
    main()
