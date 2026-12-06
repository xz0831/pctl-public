team: delegated helpers (only with an existing operator grant)

  pctl team profiles
  pctl team launch <role> --key <k>
  pctl team pair <c1> --with self · focus <c1> · unpair <c1>
  pctl team children · stop <c1>

- A profile fixes the allowed commands, workdirs, actions, expiry and limits. Launch takes a preconfigured exact role only; do not grant yourself access, unset PCTL_* context or change profiles.
- Copy the child handle (`c1`) from the launch response. Handles bind exact owned runs and never retarget; keep your original keys.
- Dispatch the task with `msg <name> "<text>"` (`pctl help msg`).
- Process start proves neither model readiness nor task completion. `pair`/`unpair` rearrange existing panes; `focus` changes the one attached client's view; `stop` closes that child's pane (external daemonized descendants may survive). A restarted controller inherits no earlier grant or children.
- Only when individually granted: `team stage <c1> --text '…'` (stored, never delivered), `team interrupt <c1>` (Ctrl-C, no guaranteed cancel), `team restart <c1> --key …`.
- On an uncertain action, inspect the children and stop or reconcile; never replay controls automatically.

More: pctl team --help
