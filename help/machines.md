machines: another computer

- Saved computers: `pctl machine list`. Run any command there: `pctl --machine <label> session list|get|read|prompt|wait|note|recall …`. Paths are that computer's.
- `pctl --host <ssh host> …` calls that computer's pctl over ssh without saving it.
- Tell an agent there: `msg <machine>:<name> "<text>"`.
- That computer's pctl server must be running; an agent never starts or stops a server and never calls `pctl bridge` (it is for the app).
- Adding or removing a saved computer is configuration for a person: `pctl machine add|remove`.
- A person's phone reaches projects, sessions and documents through `pctl web` (a person starts it and holds its token); agents do not hand out tokens.
- To let a person watch a project in a terminal: `pctl project list`, then tell them `pctl attach --project <id>`.

More: pctl machine --help
