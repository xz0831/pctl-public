status: what the words mean

`pctl session list` shows `name`, `project`, `harness`, `status` for an agent (`--full`: every field; `pctl session get <name>`: one session).

| status | meaning |
|---|---|
| idle | ready for input |
| working | working |
| blocked | waits for a person (confirm, permission, trust dialog) |
| exited | the program ended, the pane remains |
| stopped | no run |
| lost | the pane is gone because the server changed |
| unknown | the screen is not classified |

- Status comes from the screen. A menu can read as `idle`: `pctl session read <name>` before typing.
- Fields of `get`/`--full`: `agent_id`, `run_id`, `conversation`, `cwd`, `process`, `context_now`, `tell_queue` and more. A script that reads any of them passes `--full` or uses `get`.
- `pctl session list --idle-since <hours>`: idle or exited sessions quiet that long (adds `idle_hours`); close the ones whose result is in files.
- `pctl session explain <name>` says why a status was chosen.
- `pctl context <name>` lists what the harness loads at start, with bytes.
- Report friction with `pctl feedback "<what you did, what you expected>"`; no secrets.
- Errors are JSON with `error`, `error_code` and sometimes `hint`.

More: pctl session --help
