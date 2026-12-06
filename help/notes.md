notes: keep the project's thread

  pctl note "<one line>" [--kind decision|fact|lesson|todo|result] [--project P]
  pctl recall <words…> [--limit N] [--deep] [--project P] [--json]

- `note` appends one dated line with your name to `<project root>/AGENTS.docs/notes.md`. Over 1 KB it is refused: put the text in a file and note its path.
- Note when you decide something, learn a fact the next session needs, finish a result (`result` with the path), or leave a todo. One line, what and why.
- PCTL writes some lines itself: a session closed with --note/--outcome, a set main, a changed project root, a `done: <path>` told to the main.
- The file stays small by itself: the oldest lines move to `AGENTS.docs/history/<YYYY-MM>_notes.md`, one index line stays on top. No model is involved.
- `recall` prints matching lines newest first (8, at most 2 KB): the project's notes and history, its STATE, the shared memory folder; `--deep` adds conversations (slower). Use it before asking "how did we decide X".
- `pctl find <words>` searches closed sessions, shown documents and memory as JSON.
- Other computer: `pctl --machine <label> note …`.

More: pctl note --help, pctl recall --help
