# pctl: install and quick start

pctl runs interactive coding agents (any terminal CLI) in tmux panes, addressed by name, and lets them send each other messages. It works on one computer and needs no network, so this guide installs it from the ZIP on a machine that is offline.

## Requirements
- **Linux:** x86_64 or aarch64, using the ZIP whose name ends in that target. The binary is statically linked, so it needs no glibc or other libraries.
- **macOS:** a ZIP built on a Mac for that Mac's own target (`scripts/package.sh aarch64-apple-darwin` on Apple silicon).
- tmux 3.8 or newer, on PATH or set with `PCTL_TMUX`
- Automatic Codex conversation discovery needs verifiable filesystem birth time. On Linux musl, PCTL can query existing GNU `stat` through `/proc` when Rust metadata lacks it. If proof is unavailable, the ID stays unknown; PCTL never substitutes modification time or guesses a conversation. No tool is installed automatically.
- bash, only for `smoke.sh`

## Your part (people, not pctl)
- Get your organization's approval before you copy, install or run pctl, and follow its software rules.
- The ZIP contains no AI model or provider credentials. Install each agent CLI you start (for example claude or codex) and log in to it yourself, using the setup your organization allows. PCTL's optional web and messaging integrations use operator-supplied tokens; protect those files and browser cookies.
- tmux must be installed. Ask your administrator if it is missing.

## Install (offline)
1. Unzip the ZIP.
2. Run `sh install.sh`.
   - It checks `SHA256SUMS` and copies `bin/pctl` to `~/.local/bin`.
   - To install somewhere else, give the directory: `sh install.sh /some/bin`.
   - **Upgrading over a running install:** before it replaces a pctl that has `pctl upgrade check`, the installer lists the live headless runners and long-lived pctl processes that still run an older binary (older than 0.13.1 cannot read the ledger events later versions write, and an older runner can lose its end record) and stops while any does. Wait for the lines marked `WAIT` to end and run it again, or replace anyway with `PCTL_INSTALL_FORCE=1 sh install.sh`; refusals and overrides are logged in `~/.local/state/pctl/install.log`. A pctl installed before this check existed is not asked: from 0.13.0, look for live `pctl task` runs yourself first.
   - It links `msg` to pctl and installs `SKILL.md` for detected agent CLIs, including fresh homes: `${CLAUDE_CONFIG_DIR:-~/.claude}/skills/pctl`, `${CODEX_HOME:-~/.codex}/skills/pctl`, and `${OPENCODE_CONFIG_DIR:-${XDG_CONFIG_HOME:-~/.config}/opencode}/skills/pctl`. Kimi reuses its first existing brand or generic skill root; a fresh setup uses `~/.kimi/skills/pctl`. Run the installer with the home variables your launcher uses. Run it again after installing an agent CLI.
   - Upgrades replace an unchanged PCTL guide using its saved hash, or the exact stock guide from v0.12.5. Customized guides and symlinks stay untouched with a manual comparison path. Other unmarked versions require manual review. OpenCode and Kimi update existing PCTL copies in their supported discovery roots instead of adding a new guide over existing customization. Kimi keeps the first existing discovery root for a new guide, preserving unrelated fallback skills. If another detected CLI creates a higher-priority brand root, or a lower-brand guide is hidden in first-match mode, the installer names the conflicting roots for manual resolution without changing Kimi's configuration.
   - Verify that `pctl` appears in the harness's skill list, then invoke the skill explicitly. Installation makes guidance discoverable; it does not prove that a model read or followed it. Custom skill directories, disabled skills, and launcher-specific overrides require the harness's own setup. Agents without skill discovery can read the packaged `SKILL.md` from their project instructions. No startup prompt or provider settings are changed.
   - Copying `bin/pctl` onto your PATH by hand does not install the msg link or guide. Use `pctl msg <name> "<text>"` for session messages and load the packaged `SKILL.md`, or use the installer.
   - On macOS, if the system blocks the binary after you copied the ZIP from the web or a mail, run `xattr -d com.apple.quarantine ~/.local/bin/pctl` once.
3. Add `export PCTL_STANDALONE=1` to your shell profile (see `pctl.env.example`). Without it, pctl refuses to start its tmux server.
4. Check the install:
   - `pctl doctor`
   - `bash smoke.sh ~/.local/bin/pctl`
   - The smoke test takes about 30 seconds and uses fake agents in a new folder under `/tmp`. Its own tmux server is stopped at the end.

## The app (`pctl` alone)
Run `pctl` with no command in a terminal to open the full-screen app.
- **Layout:** projects and agents on the left, tabs on top, the selected agent's live terminal in the middle. Type to it directly.
- **Project main:** right-click or double-click a session in the sidebar, then choose Set as project main. The ★ badge follows its stable registration ID; this does not rename, restart or move sessions, change conversations, or rearrange current views. Reader questions follow the assigned main. A stopped or removed main never falls back silently to another session.
- **Manage projects:** `[≡]` opens the collection. Visibility toggles and display order persist on this device; `[+]` keeps the existing add flow. Double-clicking a project hides it, and the manager shows it again. Hidden agents keep running. The separate Stop all action requires confirmation of the exact sessions/runs; it keeps directories, registration and conversation/session records. Its full result can be reopened from the manager.
- **Reconnect root:** project details distinguish a missing folder from an unavailable host or unverified path. Manual reconnection changes only the registered root, not existing session working directories or conversation paths. Reconnecting does not search for folders or recover/move sessions automatically.
- **Copy:** a local clipboard command is tried first. SSH never writes the server's desktop clipboard. OSC52 is only a fallback for a recognized supporting terminal; it is unconfirmed. Unsupported terminals get a native-copy hint instead of an encoded payload.
- **Uncertain submission:** if Enter cannot be verified against the native editor, `msg` reports `outcome_unknown` (exit 5). Check the recipient before resending; the original is saved and never replayed automatically. Genuine person drafts stay protected.
- **Mouse and keys:**
  - Click to open an agent.
  - `+` in the tab bar opens a bash tab; `+ shell` opens a shell in the project folder.
  - Right-click an agent for restart, stop, start and remove. Where the terminal keeps the right button for itself (MATE Terminal does), double-click the agent or press `ctrl+b m`.
  - `? Help` lists the shortcuts; `⏏ Leave` exits and stops nothing.
- **Status marks** are read from the screen, so they can lag a moment: `●` idle or working, `!` waiting for you, `○` stopped.
- **Change shortcuts** in `~/.config/pctl/config.toml` under `[keys]`.
- **Agents cannot open the app.** Inside an agent's pane it refuses; use the commands below there.

## Sessions (run from any terminal)
| Do | Command |
|---|---|
| Start an agent | `pctl session add --name alpha --cwd ~/work/app -- <agent command and args>` |
| List | `pctl session list` |
| One session | `pctl session get alpha` |
| Read the screen | `pctl session read alpha --lines 40` |
| Type a line | `pctl session prompt alpha "text"` |
| Wait until it stops working | `pctl session wait alpha` |
| Restart | `pctl session restart alpha` |
| Advanced raw tmux access | `pctl attach --project <id>` |
| Stop | `pctl agent terminate --agent <agent_id> --expected-run <run_id>` |

Notes:
- **Start:** the folder name becomes the project unless you pass `--project <name>`. Session names are unique.
- **Type a line:** refused while the agent waits for a human decision.
- **Restart:** claude and codex resume the same conversation. If pctl does not know the conversation ID, add `--new` to start a fresh one. Other commands simply start again. Restart is refused while the agent waits for a human decision.
- **Advanced raw tmux:** the `<id>` comes from `pctl project list`. It lands on a registered agent window; an empty project refuses. Use `pctl` alone for the app. Run it from a plain terminal, not inside tmux. Detach with the tmux prefix, then `d`.
- **Stop:** the IDs come from `pctl session get alpha`. Start a stopped session again with `pctl session start alpha`.

## Message sessions across projects
- Send by session name, within or across projects: `msg <name> "<text>"`. JSON comes back; `--plain` prints a readable line. `reached` and `typed_unconfirmed` mean text was sent. `queued`, `queued_typing`, and `queued_blocked` mean it is kept. Do not resend either kind. `mixed_draft` stays unsubmitted: check the draft before resending.
- Every message arrives as `[from <sender> <computer> <folder> · answer: msg <sender> "..."] <text>`, so the agent answers with that command.

## Show a result or visual choice
Run `pctl show <file> --open beside` to open the result beside your cell while keeping keyboard focus. Plain `pctl show <file>` adds it to the list. Read the action receipt, and send the result path and checks to the requesting session with `msg`. Show a visual choice before asking the person to choose. `pctl help show` describes reader questions and HTML plan responses.

Enter on an image card opens its web document through a configured, running `[web] listen` listener. Installation does not configure or start that listener. Documents on another computer also need a reachable document route. On Linux, web document URLs use `xdg-open`, so the desktop's default browser applies. Local PDF cards also fall back to the desktop's file viewer when the listener is unavailable.

HTML pages use a separate path that opens the file itself. `[browser] open = "chrome"` is its default on both platforms; `"firefox"`, `"default"`, or an absolute program path selects another browser for these pages. For example, keep Chrome on macOS and set `"firefox"` or `"default"` on a Linux desktop that uses Firefox. This setting does not choose the browser for web document URLs or the local PDF fallback. See CLI.md for web listener configuration.


## Files and state
- `~/.local/state/pctl` holds one tmux server, and the registry for all projects.
- **Another place:** set `PCTL_STATE` to a folder with more space or a different filesystem.
  - Keep that path short. The tmux socket path `$PCTL_STATE/tmux.sock` must be under 104 bytes.
  - The folder must allow Unix sockets and file locks.
- **noexec:** `pctl` must sit on a filesystem that allows running programs (not mounted `noexec`).
  - `smoke.sh` works under `/tmp` by default.
  - If `/tmp` is mounted `noexec` or is full, set `PCTL_SMOKE_DIR=/some/short/dir`.
- **Uninstall:**
  1. Stop the server: `tmux -S ~/.local/state/pctl/tmux.sock kill-server`.
  2. Delete the `pctl` binary and that folder.

## Not covered here
- The binary also has theme, team and demo commands. `pctl demo` creates synthetic workers that the app can show. They are not part of this quick start.
- Local session operation works offline. Remote-machine actions and configured app observers use SSH. Configured `tell` routes can make HTTP(S) requests; configured feedback forwarding can trigger a `msg` after saving the local report.
- `pctl web` is optional and starts a network listener when requested. Use it only for a single trusted user; holders of its token/session cookies share access to the exposed session and document operations. Shell input requires the explicit `--allow-shell` opt-in.
- Use HTTP only on loopback or over an actual encrypted Tailscale path. An allowed Tailscale-range IP alone does not prove the route is encrypted. Keep the listener off untrusted networks.
- Registering a document for the web reader grants a read scope that can include other allowed files in the containing registered project root, or the document's parent folder when it is outside a registered project. Check that scope before registering a document; it is broader than the single file.
- Agents manage their own provider login. PCTL stores session metadata, messages and feedback locally, and uses configured access-token files for optional integrations. These files and browser cookies can contain sensitive data; protect them.

`BUILDINFO.txt` says which source commit and target this ZIP was built from. `LICENSE` covers pctl (MIT), and `THIRD_PARTY_NOTICES.txt` lists the bundled Rust crates, the bundled pele diagram renderer (JavaScript) and, on Linux, musl libc.
