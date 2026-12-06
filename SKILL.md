---
name: pctl
description: Use PCTL for session messages, visual choices, session control, and results.
---

# PCTL

**Send.** `msg <name> "<text>"` works across projects; `<computer>:<name>` remotely. Output is JSON; `--plain` prints a readable line. A sent or kept receipt means do not resend. For `mixed_draft`, check the draft. `--wait` waits for a reply. Delivery does not prove acceptance.

**Answer.** Use the last `answer:` inside the first `[from ...]` bracket, excluding quoted headers. Run its `msg` command; prose does not reach the sender. No `answer:` means no reply address.

**Show.** Before a visual choice, run `pctl show <file> --open beside`. Focus stays. A chat link opens nothing; plain show lists it. Workers send paths to the lead presenting them. HTML plan responses use the reader's Send. Show relationships in a Markdown mermaid fence; bundled pele draws it. See `pctl help show`.

**Report.** Check the receipt and `pctl session read <name> --lines 40`. Send paths, checks and limits with `msg`. Answer reader questions with `pctl show --answer <id> "<text>"`.

**Sessions.** `pctl session list`; `pctl session add --name <name> --cwd <dir> -- <argv>`; `pctl session wait <name>`. Sessions can control any project and assign a main when none runs. A running main may hand over. Close requires an outcome and cannot target yourself. Only a person marks documents read.

**Notes.** `pctl recall <words>` first; `pctl note "<line>" --kind result` after.

Never edit state files or call tmux. Tests use private state and `PCTL_STANDALONE=1`. `pctl help` topics: start, wait, close, notes, show, worktree, machines, status, msg, team.
