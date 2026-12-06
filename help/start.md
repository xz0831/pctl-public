start: begin, restart and bring back a session

  pctl session add --name <name> --cwd <dir> [--project P] [--task <file>] [--read <doc>]… [--memory "<words>"] -- <harness argv>

- The name is the address other agents `tell`; a lead is usually `<short>-main`. The project is --project; else your own project (a lead's workers join the lead's project); else the registered project whose root holds --cwd (or whose repository it is a worktree of); else a new project named by the folder.
- --task/--read/--memory give the new session ONE first prompt (the task file, the documents to read first, matching memory lines) once its input line shows. Give a worker the task file and only the docs it needs.
- Claude gets a fixed conversation id; Codex's is recorded after its first turn (`pctl session get`).
- Wait for the input line before sending work: `pctl session read <name>`. A numbered menu is not the input line.
- Resting session: `pctl session restart <name>` (same conversation; refused while working or blocked, `--force` cuts a turn, `--new` starts a new conversation).
- Stopped session: `pctl session start <name>`.
- After a closed session or a reboot: `pctl session add --name <n> --cwd <dir> --conversation <id> -- <same argv>`; `pctl session restore` revives lost ones.
- Inside a session, `pctl session whoami` prints your own name.

More: pctl session add --help
