# PCTL

PCTL is a control plane for interactive coding agents. It runs Claude Code, Codex, OpenCode, and other terminal-based agents in named sessions. Operators can follow live terminals, switch between projects, and respond when an agent needs input. The CLI lets agents and scripts inspect sessions, launch worktree workers, and send messages to local or remote sessions.

PCTL was built and run on a four-Mac agent cluster. It was retired in December 2026 in favor of Orca and is no longer maintained.

## Architecture

- The Rust core keeps a registry and runtime state per state directory. The tmux backend runs agent processes in a dedicated server, independent of the terminal UI. Harness adapters interpret session state and recover conversation identity where supported.
- The CLI and terminal UI share the session controls. An SSH bridge routes remote requests to the computer that owns the session.
- The web listener embeds the browser app in the Rust binary. It serves session navigation, conversation views, terminal input, and Artifacts. The `mdv` crate provides the terminal document reader, and `mdweb` serves isolated document previews and diagrams.

PCTL assumes a trusted operator and state directory. Use the documented loopback or authenticated tailnet deployment for the web interface.

## Build and try it

Use Rust 1.99 or later and tmux 3.8 or later. The source supports macOS on Apple silicon and Linux. Python 3 is used by the integration scripts.

```sh
cargo build --release --locked
target/release/pctl --help
```

The demo starts four synthetic workers in an isolated state directory and makes no model calls. Quit the terminal UI with `Ctrl+B`, then `q`.

```sh
demo_state=$(mktemp -d)
PCTL_STANDALONE=1 target/release/pctl --state "$demo_state" demo
target/release/pctl --state "$demo_state"
tmux -S "$demo_state/tmux.sock" kill-server
```

Run the workspace tests with `cargo test --locked --workspace`. The retained integration scripts in [tests/](tests/) use isolated state and synthetic inputs.

## Reference

- [CLI and JSON contracts](CLI.md)
- [Agent guide](SKILL.md)
- [Terminal behavior](docs/terminals.md)
- [Conversation windowing design](docs/2026-10-25_conversation_part_windows_v1.md)
- [Reader browsing example](examples/reader-browse/)
- [Offline packaging and installation](packaging/QUICKSTART.md)

PCTL builds on the MIT-licensed PCTL 0.6.0 prototype by Pikk. See [LICENSE](LICENSE) and [third-party notices](THIRD_PARTY_NOTICES.txt).
