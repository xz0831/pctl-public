wait: message, wait, read and press keys

- `msg <name> "<text>"` sends text (`--wait` adds the session's last lines once it stops working). Output is JSON. `reached` and `typed_unconfirmed` mean sent; `queued`, `queued_typing`, and `queued_blocked` mean kept. Do not resend. For `mixed_draft`, check the draft.
- `pctl session prompt <name> "<text>"` pastes and presses Enter. "delivered; acceptance unverified" is not proof; confirm with `wait --until working`.
- `pctl session wait <name> [--until idle --until blocked …] [--timeout-ms N]`: without --until, until it is not working. `--match "<text>"` waits for text on the visible screen or the last 200 lines.
- `pctl session read <name> [--lines N]`: the screen tail (20 lines for an agent).
- A `blocked` session waits for a person's decision. `msg` keeps the message; `prompt` refuses it. To answer a dialog your task needs: `pctl session keys <name> Down Enter` (named keys only: Escape Enter Tab BTab Up Down Left Right BSpace Space, digits, y, n; at most 32 per call). Type text with `prompt`, not keys.
- You may type only into a shell session you started yourself.
- Status comes from the screen: read before typing when it matters.

More: pctl session wait --help
