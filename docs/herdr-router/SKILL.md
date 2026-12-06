---
name: herdr
description: "Control named Herdr workers from an outside Hermes or DSH router through explicit session/host selectors and guarded msg delivery."
---

# Herdr from an outside router

Hermes and DSH stay outside Herdr. `HERDR_ENV` identifies a caller's inherited pane;
it is not permission to use Herdr. Do not invent Herdr or PCTL caller variables.
Use this skill when Herdr control is requested, and operate only the requested targets.

## Discover and bind the namespace

Read `herdr --help`, then the relevant command group (`herdr agent`, `herdr pane`,
`herdr workspace`, `herdr session`, `herdr machine`). Never run bare `herdr` for
discovery; it opens a TUI. Do not probe mutating commands with missing arguments.

For local control, carry `herdr --session <session>` through every command.
An agent name or pane ID belongs to that host and server session only. Discover
with `agent list` and `pane list`; take IDs from JSON responses. Do not use the
UI-focused pane or default session as a fallback for a missing target.

For saved SSH machines, use `herdr --machine <profile> ...` consistently. Profiles
are enabled saved names or IDs, not arbitrary SSH targets. Their remote session
is part of the profile. Do not combine `--machine` and `--session`, or create or
change a profile as a discovery step. Forwarding requires an existing compatible
remote server and never falls back to Local. On failure inspect state before retrying.

`herdr status` reports the client/server versions. A mismatch does not authorize
a server restart. Updates and shared-server lifecycle belong to the environment operator.

## Read and start workers

```bash
herdr --session <session> agent list
herdr --session <session> agent get <name>
herdr --session <session> agent read <name> --source visible --format ansi
```

`visible` is a passive viewport read. For transcript reading use `recent-unwrapped`
with a bounded `--lines`; alternate-screen history collection can scroll an idle
application and then restore it. Use a result file if the complete answer is not visible.

Create layout only when the requested work needs it, preserving focus and cwd:

```bash
herdr --session <session> workspace create --cwd /home/user/my-project --label my-project --no-focus
# Read .result.root_pane.pane_id; use that returned pane below.
# Fresh Codex conversation:
herdr --session <session> agent start proj-worker --kind codex --pane <pane-id> -- \
  -c 'shell_environment_policy.set.HERDR_PANE_ID="<pane-id>"' \
  -c 'shell_environment_policy.set.HERDR_SESSION="<session>"' -m <model>
# Or resume an existing Codex conversation:
herdr --session <session> agent start proj-worker --kind codex --pane <pane-id> -- \
  -c 'shell_environment_policy.set.HERDR_PANE_ID="<pane-id>"' \
  -c 'shell_environment_policy.set.HERDR_SESSION="<session>"' resume <conversation-id>
# Or the requested Claude Code harness:
herdr --session <session> agent start proj-worker --kind claude --pane <pane-id> -- --model <model>
```

Use the actual returned pane ID and selected session in both Codex overrides, for
fresh conversations and resumes. A bare Codex launch can use a shared app-server
whose tool shells carry another terminal's environment and process ancestry. These
per-launch overrides give its tool shells the current Herdr pane and session, so
`msg` names the correct worker. When migrating
from PCTL, resume the native conversation with these overrides and omit the old
per-run `shell_environment_policy.set.PCTL_*` overrides. Claude Code's Bash tool
inherits the Herdr pane context without these Codex options.

An existing shell pane must be at its interactive prompt with no foreground job.
Use the harness/model/cwd chosen for the task. `agent start` does not create layout;
it returns after recognized startup readiness or reports a startup dialog/timeout.
Names follow the current occupant and are cleared on replacement or exit. Read and
resolve any authorized startup dialog deliberately; a timeout is not permission to
launch the same worker again.

## Send through msg

Use the guarded msg backend, rather than stock `agent prompt`:

```bash
MSG_HERDR_SESSION=<session> msg proj-worker "Read the task file and do the assigned work."
MSG_HERDR_SESSION=<remote-session> msg host-b:proj-worker "Read the task file and do the assigned work."
```

Cross-host msg uses the existing SSH route and requires the matching msg binary on
the destination host. Its selected remote session must agree with the Herdr machine
profile used for reads. The sender line preserves the source host and reply address.
Inside a named Herdr pane, msg discovers the inherited session and live named agent;
`msg <gateway>` keeps the configured A2A route, daily context, `--thread` and `--context`.

msg checks a recognized idle/done occupant and PCTL's empty-composer detector, pastes
without Enter, then checks the occupant and composer again. It submits only its own
observed paste, including supported native paste placeholders. Busy, blocked, unknown,
nonempty or changed targets refuse. A post-preflight mix stays in the editor unsubmitted:
`mixed_draft` is the existing JSON result (the `mixed` outcome). Do not automatically
retry it or clear the editor. Let the person inspect it.

This is PCTL parity: a remaining window exists between the final read and Enter.
The read/check/Enter sequence is not an atomic Herdr operation.

`reached` means the agent was observed starting. `typed_unconfirmed` and
`outcome_unknown` may already have sent input; never replay them automatically.
After an uncertain result read the same host/session/occupant and retained receipt.
No terminal message queue is introduced by this backend.

## Wait, collect and close

```bash
herdr --session <session> agent wait proj-worker --timeout 120000
herdr --session <session> agent read proj-worker --source recent-unwrapped --lines 100
```

Idle/done are lifecycle states, not proof the task succeeded. Inspect the result,
files and exit receipts before reporting completion. `blocked` is a recognized dialog;
`unknown` does not establish readiness. Keep the task with its original owner.

Close only resources created for this task or explicitly authorized for closure.
After results are retained, inspect `pane process-info` and end the owned worker
with its harness's normal exit, then close the explicit owned pane:

```bash
herdr --session <session> agent send-keys proj-worker ctrl+c
herdr --session <session> pane process-info --pane <pane-id>
herdr --session <session> pane close <pane-id>
```

A single interrupt may only cancel a turn; read back before deciding the worker exited.
Never stop a shared server or close another person's pane as cleanup. Disposable named
test sessions may be stopped only when this task created them; retain evidence first.
