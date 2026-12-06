worktree: split code work

  pctl session add --name <n> --cwd <repo> --worktree <short>/<topic> [--base <ref>] -- <harness argv>
  pctl worktree list

- The worktree is `<repo>-wt-<name>` next to the repo and becomes the session's cwd; its branch is made from --base (default: the current branch of --cwd). Any harness works.
- Refused, and nothing is created: an existing branch or folder, a path git still remembers, uncommitted files in --cwd, a detached HEAD without --base, a bare repo, a name with characters other than letters, digits, `-`, `_`, `.`.
- A new folder usually shows a trust question first: pctl reports the session as `blocked`. `tell` refuses it; answer with `pctl session keys <name> Enter` (see `pctl help wait`), then send the work.
- Finish: the lead reviews the diff and tests, merges into the base, then `pctl session close <name>` (the clean worktree goes to the Trash, the branch stays).
- Only the worktree, no session: `pctl worktree remove <name>`; it needs no run, a clean tree on its own branch, and the branch merged. There is no --force.
- Work that will not be merged is reported, not deleted.

More: pctl worktree --help
