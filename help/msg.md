msg: send a message to an agent

Use `msg <name> "<text>"` across projects, or `msg host:name "<text>"` for another host. A2A names and `codex:<prefix>` are also targets. Text `-` reads stdin. `--wait` waits for a reply when supported. `--thread <name>` names a conversation; `--context <key>` sets its key instead. Output is JSON; `--plain` prints a readable line.

A notice or a successful send does not prove a model read the message. Check the receipt and recipient when the outcome matters.

More: msg --help
