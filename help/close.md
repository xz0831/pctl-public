close: finish a worker

  pctl session close <name> --outcome accepted|reworked|escalated|abandoned [--note "<why>"]

- Do it once the result is in files (and the project's STATE). outcome: accepted as delivered, reworked (accepted after your fixes), escalated (handed to a stronger model), abandoned. An agent must give --outcome (`outcome_required` otherwise): the records measure which model fits which work.
- Only settled sessions close: working or blocked ones are refused (`busy`), there is no --force. Stop one on purpose with `pctl agent terminate`.
- You may close sessions of any project, never yourself.
- The answer is the record that brings the session back: harness, cwd, conversation id. It is also kept in `<state>/closed.jsonl`. Note the conversation id in your STATE row.
- A worktree session: a clean worktree folder goes to the Trash, an unmerged branch is kept (`branch_kept`); a dirty one is left as it is (`kept_worktree`) and the session is unregistered anyway.
- Documents the session showed are retired. The conversation is not deleted: `pctl help start` shows how to continue it.
- `--note` and `--outcome` also leave a `result` line in the project's notes when it keeps notes.

More: pctl session close --help
