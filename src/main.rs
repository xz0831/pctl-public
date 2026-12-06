use anyhow::{Context, Result};
use clap::builder::TypedValueParser;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, parser::ValueSource};
use pctl::Core;
use pctl::action::{Action, Actor, do_action};
use serde_json::json;
use std::io::IsTerminal;
use std::path::PathBuf;
#[derive(Parser)]
#[command(
    version = pctl::VERSION,
    about = "Agents and tasks."
)]
struct Args {
    /// State folder (default ~/.local/state/pctl).
    #[arg(long, global = true, env = "PCTL_STATE", hide_env_values = true)]
    state: Option<PathBuf>,
    /// tmux program (default: on PATH).
    #[arg(long, global = true, env = "PCTL_TMUX", hide_env_values = true)]
    tmux: Option<PathBuf>,
    /// Save an appearance preset for this state (`pctl theme --list` shows them).
    #[arg(long, global = true, hide_possible_values = true)]
    theme: Option<pctl::theme::ThemeName>,
    /// Without a command on an interactive terminal: open the pctl app.
    #[command(subcommand)]
    cmd: Option<Cmd>,
}
#[derive(Subcommand)]
enum UpgradeCmd {
    /// Read-only. Lists every live runner and long-lived pctl process of this state with the
    /// version of the binary it runs; exits 1 while any is older than the first version that
    /// tolerates the ledger kinds later versions write (0.13.1) or cannot be read, 3 when the
    /// process list is unavailable.
    Check {
        /// JSON for agents; the default is one line per process.
        #[arg(long)]
        json: bool,
    },
}
#[derive(Subcommand)]
enum HerdrCmd {
    /// Run by the launch shell inside a new pane: claim a launch ticket and print its argv.
    #[command(hide = true)]
    Launch { ticket: String },
    /// The launch shell Herdr's [terminal] default_shell must name.
    Shell {
        #[command(subcommand)]
        cmd: HerdrShellCmd,
    },
    /// Whether Herdr's [terminal] default_shell is this PCTL's launch shell; exit 1 when not.
    Check,
}
#[derive(Subcommand)]
enum HerdrShellCmd {
    /// Write the launch shell and print the default_shell line to put in Herdr's config.
    Install {
        /// Where to write it; default `$XDG_DATA_HOME/pctl/herdr-shell` (~/.local/share/...).
        #[arg(long, value_name = "PATH")]
        path: Option<PathBuf>,
        /// The person's shell it becomes; default $SHELL, else /bin/sh. PCTL_HERDR_SHELL overrides it per environment.
        #[arg(long, value_name = "PATH")]
        shell: Option<PathBuf>,
    },
}
#[derive(Subcommand)]
enum Cmd {
    #[command(hide = true)]
    HerdrQueueFlush,
    /// The person's inbox.
    Inbox(pctl::poh::inbox::Options),
    /// Headless tasks.
    Task {
        #[command(subcommand)]
        cmd: pctl::poh::command::Command,
    },
    Doctor,
    /// Upgrade preflight.
    Upgrade {
        #[command(subcommand)]
        cmd: UpgradeCmd,
    },
    /// Scheduled, limit-aware jobs in existing sessions.
    Jobs {
        #[command(subcommand)]
        cmd: pctl::jobs::Command,
    },
    /// Delegated lifecycle/layout for policy-authorized local profiles.
    Team {
        #[command(subcommand)]
        cmd: pctl::orchestration::Command,
    },
    /// Other computers saved by `pctl machine`; reach them with `--machine <label>`.
    Machine {
        #[command(subcommand)]
        cmd: MachineCmd,
    },
    /// Internal: serve one `Remote` client over stdin and stdout. ssh starts this, not people.
    #[command(hide = true)]
    Bridge,
    /// Internal: a status read starts this to send a session's stalled hold to `[tell]
    /// stall_notice`, after the read. It sends nothing unless that hold is stalled and marked.
    #[command(hide = true)]
    StallNotice {
        name: String,
    },
    #[command(hide = true)]
    DeliverHeld {
        name: String,
        run: String,
        lock_fd: i32,
        caller_binary: String,
    },
    /// Inspect or save this state's visual theme (no agent controls).
    #[command(
        after_help = "Show or set the built-in theme; --new writes your own theme file to edit; --list shows all."
    )]
    Theme {
        name: Option<pctl::theme::ThemeName>,
        /// Write ~/.config/pctl/themes/NAME.toml (or under $XDG_CONFIG_HOME) to edit; the app's
        /// theme picker shows it.
        #[arg(long, value_name = "NAME", conflicts_with = "name")]
        new: Option<String>,
        /// The built-in theme a new file starts from (default portal).
        #[arg(long, requires = "new")]
        from: Option<pctl::theme::ThemeName>,
        /// Built-in themes and your own, with any problems in the files.
        #[arg(long, conflicts_with_all = ["name", "new"])]
        list: bool,
    },
    Project {
        #[command(subcommand)]
        cmd: ProjectCmd,
    },
    Agent {
        #[command(subcommand)]
        cmd: AgentCmd,
    },
    Layout {
        #[command(subcommand)]
        cmd: LayoutCmd,
    },
    Input {
        #[command(subcommand)]
        cmd: InputCmd,
    },
    /// Start, watch and message sessions by name.
    Session {
        #[command(subcommand)]
        cmd: SessionCmd,
    },
    /// Reconcile Herdr presentation with the project roster.
    Hook {
        event: String,
    },
    /// Worktrees made by `session add --worktree`: list, and remove when merged.
    Worktree {
        #[command(subcommand)]
        cmd: WorktreeCmd,
    },
    /// Send a message with `msg <to> <text>`.
    #[command(
        override_usage = "msg [OPTIONS] <TO> <TEXT>",
        after_help = "Target: a session, `<machine>:<name>`, A2A (`[tell.a2a.<name>]`) or `codex:<prefix>`. Prepends `[from <me> <host> <cwd>]`. Exit: 0 sent/kept, 1 refused, 2 usage, 3 no token, 4 no connection, 5 unsent or mixed draft (unsubmitted), 6 hold failed."
    )]
    Msg {
        to: String,
        /// Message text; `-` reads standard input (up to 64 KiB).
        text: String,
        /// Wait for a session to stop working: last lines (40; 20 for an agent), or an A2A reply.
        #[arg(long)]
        wait: bool,
        /// A2A conversation key; the default is one per sender per day.
        #[arg(long)]
        context: Option<String>,
        /// A2A conversation `thread-<name>-<to>` (cards: CLI.md).
        #[arg(long, conflicts_with = "context")]
        thread: Option<String>,
        /// One human line instead of JSON.
        #[arg(long)]
        plain: bool,
        /// The sender line of a computer that ran this over ssh. Refused unless this is an ssh login.
        #[arg(long, hide = true)]
        from_line: Option<String>,
    },
    /// Read a Markdown file or folder in the terminal (needs an interactive terminal).
    #[command(after_help = "Search, copy, and ask the project's main agent about a passage.")]
    View {
        path: PathBuf,
        /// Project whose main receives questions; defaults to the document path.
        #[arg(long)]
        project: Option<String>,
        /// portal or garage.
        #[arg(long, value_parser = ["portal", "garage"])]
        look: Option<String>,
        #[arg(long)]
        dark: bool,
        /// Set by the app for a document on another computer: no clipboard command runs here.
        #[arg(long, hide = true)]
        remote: bool,
    },
    /// Search past decisions: JSON hits, newest first (read-only).
    #[command(
        after_help = "Searches the project's AGENTS.docs/ (or STATE.md), its closed sessions and their transcripts, shown documents and the `[memory] dir` folder. Every word must occur on a line, in any case."
    )]
    Find {
        #[arg(required = true)]
        words: Vec<String>,
        /// A project name or ID. Default: the caller's session project, else the cwd's project.
        #[arg(long, conflicts_with = "all_projects")]
        project: Option<String>,
        /// Every registered project.
        #[arg(long)]
        all_projects: bool,
        /// At most this many hits (1 to 50). Default 20; 8 when an agent runs it.
        #[arg(long, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..=pctl::find::MAX_LIMIT as u64))]
        limit: Option<usize>,
        /// Include tool output in transcript matches.
        #[arg(long)]
        tools: bool,
        /// Search transcripts modified in the last N days.
        #[arg(long, default_value_t = 90)]
        since: u64,
    },
    /// Write one line to the project's AGENTS.docs/notes.md.
    Note {
        /// One line of at most 1 KB; longer text goes in a file and its path in the note.
        text: String,
        #[arg(long, default_value = "fact", value_parser = pctl::notes::KINDS)]
        kind: String,
        /// A project name or ID. Default: the caller's session project, else the cwd's project.
        #[arg(long)]
        project: Option<String>,
    },
    /// Search notes, STATE and shared memory, newest first; transcripts with --deep.
    Recall {
        #[arg(required = true)]
        words: Vec<String>,
        /// At most this many lines (1 to 50); the output is also cut at 2 KB.
        #[arg(long, default_value_t = pctl::notes::RECALL_LIMIT, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..=50))]
        limit: usize,
        /// Also search the session transcripts (slower).
        #[arg(long)]
        deep: bool,
        /// A project name or ID. Default: the caller's session project, else the cwd's project.
        #[arg(long)]
        project: Option<String>,
        /// JSON instead of `file:line: text` lines, and no 2 KB cut.
        #[arg(long)]
        json: bool,
    },
    /// Herdr launch shell.
    Herdr {
        #[command(subcommand)]
        cmd: HerdrCmd,
    },
    /// Herdr person-door keys: print, check collisions, install the free ones.
    #[command(
        after_help = "Without flags: the `[[keys.command]]` block. --check: each key is free, taken by a Herdr default, taken by your config, or already ours. --install: add only the free keys between the pctl markers."
    )]
    Keys {
        /// Report every key and exit non-zero when one is taken by something else.
        #[arg(long, conflicts_with = "install")]
        check: bool,
        /// Add the free keys between the pctl markers; every other line stays as it is.
        #[arg(long)]
        install: bool,
        /// The Herdr config to read or write; default is Herdr's own path.
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
        /// A saved `herdr --default-config` output instead of running herdr.
        #[arg(long, value_name = "PATH")]
        defaults: Option<PathBuf>,
        /// JSON instead of lines.
        #[arg(long)]
        json: bool,
    },
    /// The files a session's harness loads at start for its cwd, in bytes.
    Context {
        /// Session name.
        name: String,
    },
    /// A small note about what pctl does badly, kept for the people who build pctl.
    #[command(
        after_help = "Keeps the note, the caller's latest error when requested, and (with `[feedback] to`) sends one short `msg`."
    )]
    Feedback {
        /// Attach the caller's latest sanitized error.
        #[arg(long, conflicts_with_all = ["list", "done"])]
        with_last_error: bool,
        /// The note; `-` reads standard input.
        text: Option<String>,
        /// Read the note from this file; `-` reads standard input.
        #[arg(long, value_name = "PATH", conflicts_with = "text")]
        file: Option<PathBuf>,
        /// Newest first, one line each.
        #[arg(long, conflicts_with_all = ["text", "file", "done", "note"])]
        list: bool,
        /// With --list: one JSON array instead of one line per record.
        #[arg(long, requires = "list")]
        json: bool,
        /// Move this record from --list to done/ for the pctl team; a person or <project>-main.
        #[arg(long, value_name = "FILE", conflicts_with_all = ["text", "file", "list"])]
        done: Option<String>,
        /// Why it was done; only with --done.
        #[arg(long, requires = "done")]
        note: Option<String>,
    },
    /// Show the person a file or folder (it appears in the side bar as `new`).
    #[command(
        after_help = "One notice; opens only with --open. Answer a `pctl view` question with --answer; --list prints documents as JSON."
    )]
    Show {
        path: Option<PathBuf>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        note: Option<String>,
        /// A project name or ID. Default: the project of the session that runs this.
        #[arg(long)]
        project: Option<String>,
        /// Answer question REQ_ID; TEXT `-` reads standard input.
        #[arg(long, num_args = 2, value_names = ["REQ_ID", "TEXT"], conflicts_with_all = ["path", "list", "read"])]
        answer: Option<Vec<String>>,
        #[arg(long, conflicts_with_all = ["path", "read", "done"])]
        list: bool,
        /// With --list: every field of each document (an agent gets id, title, kind, new and path).
        #[arg(long, requires = "list")]
        full: bool,
        /// With --list: the retired documents too.
        #[arg(long, requires = "list")]
        all: bool,
        /// With --list: only this kind (document, page, image, pdf or other).
        #[arg(long, requires = "list", value_parser = ["document", "page", "image", "pdf", "other"])]
        kind: Option<String>,
        /// Take a document (ID, or the path it was shown with) off the lists. The file stays;
        /// showing it again brings it back. Sessions may retire documents across projects.
        #[arg(long, value_name = "ID|PATH", conflicts_with_all = ["path", "read", "answer", "open"])]
        done: Option<String>,
        /// Mark a document read (the app does this when the person opens it).
        #[arg(long, value_name = "ID", conflicts_with = "path")]
        read: Option<String>,
        /// Ask the person's app to open it: beside this session's cell (without moving focus), or
        /// as a tab of the project. Pictures are recorded but not opened.
        #[arg(long, value_parser = pctl::docs::OPEN_WAYS, conflicts_with_all = ["answer", "list", "read"])]
        open: Option<String>,
    },
    /// Ask the person's app to bring a worker next to you (`--beside`) or away (`--away`).
    #[command(
        after_help = "You say which worker; the app decides the tab and cell, and never moves the cell the person is using or a pinned tab. Answers with one line."
    )]
    Place {
        session: String,
        #[arg(long, conflicts_with = "away")]
        beside: bool,
        #[arg(long)]
        away: bool,
    },
    Skill {
        #[command(subcommand)]
        cmd: SkillCmd,
    },
    /// The note habit in Claude Code: a pointer at start, the thread after a compaction, a nudge.
    Hooks {
        #[command(subcommand)]
        cmd: HooksCmd,
    },
    Client {
        #[command(subcommand)]
        cmd: ClientCmd,
    },
    /// Attach a raw tmux client to a project's agent window.
    #[command(
        after_help = "Without --project: the most recently used project. `pctl` alone opens the app instead."
    )]
    Attach {
        #[arg(long)]
        project: Option<String>,
    },
    /// PCTL mobile: projects, sessions and documents on a phone or tablet.
    #[command(
        args_conflicts_with_subcommands = true,
        after_help = "Off unless started; loopback or Tailscale only, with one token from a 0600 file."
    )]
    Web {
        #[command(subcommand)]
        command: Option<WebCmd>,
        /// IP:PORT on loopback or an address in Tailscale's IPv4 or IPv6 ranges.
        #[arg(long)]
        listen: Option<String>,
        /// File holding the access token (mode 0600, at least 32 characters).
        #[arg(long)]
        token_file: Option<PathBuf>,
        /// Internal isolated-original service address (loopback or tailnet).
        #[arg(long)]
        docs_listen: Option<String>,
        /// Allow input into plain shell panes (off by default).
        #[arg(long)]
        allow_shell: bool,
    },
    /// Create two synthetic projects with two native agent panes each.
    Demo,
    /// Synthetic fixture harness; no model is called.
    Worker {
        #[arg(long, default_value = "fixture")]
        label: String,
        #[arg(long, default_value_t = 0)]
        tick_ms: u64,
    },
}
#[derive(Subcommand)]
enum WebCmd {
    /// List or revoke remembered devices.
    Devices {
        #[arg(long, conflicts_with = "revoke_all")]
        revoke: Option<String>,
        #[arg(long)]
        revoke_all: bool,
    },
    /// Show a one-use login QR, valid for 60 seconds.
    Qr {
        /// Compatibility flag: login always uses [web] listen.
        #[arg(long)]
        docs: bool,
    },
}
#[derive(Subcommand)]
enum MachineCmd {
    /// Save this computer after its bridge answers the hello.
    Add {
        label: String,
        #[arg(value_name = "ssh-target")]
        ssh_target: String,
    },
    /// Every saved machine, in file order.
    List,
    /// Reachable or not, host name, pctl version, pctl server and agent count.
    Status,
    Remove {
        label: String,
    },
    Rename {
        old: String,
        new: String,
    },
    Enable {
        label: String,
    },
    Disable {
        label: String,
    },
    /// This computer's install id; `--new` makes a fresh one (a copied state that shares one).
    Id {
        #[arg(long)]
        new: bool,
    },
}
#[derive(Subcommand)]
enum ProjectCmd {
    /// Assign a registered session as project main without moving or restarting it.
    Main {
        project: String,
        session: Option<String>,
        #[arg(long)]
        predecessor_conversation: Option<String>,
        #[arg(long)]
        predecessor_memory: Option<PathBuf>,
    },
    Add {
        #[arg(long)]
        name: String,
        #[arg(long)]
        root: PathBuf,
    },
    List,
    /// Remove an empty project registration (no sessions or listed documents).
    Remove {
        project: String,
    },
    Rename {
        #[arg(long)]
        project: String,
        #[arg(long)]
        name: String,
    },
    /// Print the root, or correct it as this project's main or the person.
    Root {
        /// A project name or ID.
        project: String,
        dir: Option<PathBuf>,
    },
}
#[derive(Subcommand)]
enum AgentCmd {
    Add {
        #[arg(long)]
        project: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        cwd: PathBuf,
        #[arg(long, default_value = "generic")]
        adapter: String,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Edit a stopped profile. Existing runs must first be explicitly terminated; a new name alone
    /// is a rename, which a running session takes too.
    Edit {
        #[arg(long)]
        agent: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        cwd: PathBuf,
        #[arg(long, default_value = "generic")]
        adapter: String,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Opt in to literal single-line PTY paste + separate Enter while stopped.
    ConfigureInput {
        #[arg(long)]
        agent: String,
        #[arg(long, value_parser = ["native", "terminal-line"])]
        mode: String,
    },
    /// Resolve the caller-claimed PCTL_* environment for a newly launched run.
    Identity,
    /// Publish a bounded self-report, kept separate from observed task state.
    Report {
        #[arg(long)]
        agent: String,
        #[arg(long)]
        expected_run: String,
        #[arg(long, value_parser = ["working", "waiting", "blocked", "completed", "unknown"])]
        status: String,
        #[arg(long)]
        summary: String,
        #[arg(long, default_value_t = 60)]
        ttl_seconds: u64,
    },
    /// Send the literal Ctrl-C key. This does not guarantee SIGINT or cancellation.
    Interrupt {
        #[arg(long)]
        agent: String,
        #[arg(long)]
        expected_run: String,
    },
    List,
    Inspect {
        #[arg(long)]
        agent: String,
    },
    Start {
        #[arg(long)]
        agent: String,
    },
    Focus {
        #[arg(long)]
        agent: String,
        #[arg(long)]
        expected_run: String,
    },
    Terminate {
        #[arg(long)]
        agent: String,
        #[arg(long)]
        expected_run: String,
    },
    Restart {
        #[arg(long)]
        agent: String,
        #[arg(long)]
        expected_run: String,
    },
}
#[derive(Subcommand)]
enum LayoutCmd {
    /// Pack workers tabs by session name, four per tab (including the viewed tab).
    Tidy {
        /// Project name or ID; defaults to the caller's session or cwd's project.
        #[arg(long)]
        project: Option<String>,
    },
    Pair {
        #[arg(long)]
        agent: String,
        #[arg(long)]
        expected_run: String,
        #[arg(long)]
        with_agent: String,
        #[arg(long)]
        with_run: String,
    },
    Split {
        #[arg(long)]
        agent: String,
        #[arg(long)]
        expected_run: String,
    },
    Zoom {
        #[arg(long)]
        agent: String,
        #[arg(long)]
        expected_run: String,
    },
}
#[derive(Subcommand)]
enum InputCmd {
    Draft {
        #[arg(long)]
        agent: String,
        #[arg(long)]
        expected_run: String,
        #[arg(long)]
        from_file: PathBuf,
    },
    /// Read this run's local draft without transmitting it.
    ReadDraft {
        #[arg(long)]
        agent: String,
        #[arg(long)]
        expected_run: String,
    },
    /// Explicit transmission of one printable line, with no Enter. Requires opt-in.
    /// A harness may act immediately; this is not a safe local staging action.
    Paste {
        #[arg(long)]
        agent: String,
        #[arg(long)]
        expected_run: String,
        #[arg(long)]
        text: String,
    },
    /// Explicit Enter keystroke. Requires terminal-line opt-in; no approval guessing.
    Submit {
        #[arg(long)]
        agent: String,
        #[arg(long)]
        expected_run: String,
    },
    /// Test harness only. Sends a printable single line and newline. No retries.
    SendFixture {
        #[arg(long)]
        agent: String,
        #[arg(long)]
        expected_run: String,
        #[arg(long)]
        text: String,
    },
}
#[derive(Subcommand)]
enum WorktreeCmd {
    /// Session, status, path, branch, base, dirty files, commits ahead, merged, locked.
    List,
    /// Move a stopped session's clean, merged worktree to ~/.Trash, prune it, delete the merged
    /// branch and unregister the session. Refused otherwise; there is no --force.
    Remove { name: String },
}
#[derive(Subcommand)]
enum SessionCmd {
    /// Swap an idle, stale Claude Code, Codex or OpenCode session to its installed build,
    /// preserving its conversation. `--idle` moves every quiet stale session (needs
    /// `[refresh] enabled = true`); with `--dry-run` it only shows what would move.
    Refresh {
        #[arg(required_unless_present = "idle", conflicts_with = "idle")]
        name: Option<String>,
        #[arg(long)]
        idle: bool,
        #[arg(long, requires = "idle")]
        dry_run: bool,
    },
    /// Hold this session out of refresh until --off.
    Protect {
        name: String,
        #[arg(long)]
        off: bool,
    },
    /// Explain the screen status, matching rule and considered rows (1-based screen rows).
    Explain {
        name: String,
    },
    /// Sessions and status.
    List {
        /// All session get fields.
        #[arg(long)]
        full: bool,
        /// Both runtimes, labeled.
        #[arg(long, conflicts_with = "idle_since")]
        all_runtimes: bool,
        /// Exact project name.
        #[arg(long)]
        project: Option<String>,
        /// Exact session.
        #[arg(long)]
        name: Option<String>,
        #[arg(long, value_parser = ["idle", "working", "blocked", "done", "stopped", "lost", "exited", "unknown"])]
        status: Option<String>,
        /// Quiet hours.
        #[arg(long, value_name = "HOURS")]
        idle_since: Option<f64>,
    },
    Get {
        name: String,
    },
    /// Rename the session and its harness chat.
    Rename {
        name: String,
        new_name: String,
    },
    /// Register in the cwd's project, opt in to terminal input, and start.
    Add {
        #[arg(long)]
        name: String,
        #[arg(long)]
        cwd: PathBuf,
        /// Project. Default: caller's project; else cwd's registered project/repo; else cwd's folder name.
        #[arg(long)]
        project: Option<String>,
        /// Resume an existing conversation.
        #[arg(long)]
        conversation: Option<String>,
        /// Create <repo>-wt-<name> on a new branch; requires a clean base.
        #[arg(long, value_name = "BRANCH")]
        worktree: Option<String>,
        /// Start point of the branch and where it should merge back (default: the cwd's branch).
        #[arg(long, requires = "worktree")]
        base: Option<String>,
        /// OpenCode provider/model in a private server for this session.
        #[arg(long)]
        model: Option<String>,
        /// Existing task file, relative to --cwd. Send one first prompt once ready.
        #[arg(long, value_name = "FILE")]
        task: Option<PathBuf>,
        /// A document the first prompt says to read first (repeatable; needs --task or --memory).
        #[arg(long, value_name = "DOC")]
        read: Vec<PathBuf>,
        /// Search only shared memory and add its top lines to the one start packet.
        #[arg(long, value_name = "WORDS")]
        memory: Option<String>,
        /// Herdr shell readiness deadline in seconds.
        #[arg(long, default_value_t = 20)]
        start_timeout: u64,
        /// Deliberate root for a project not yet in the ledger.
        #[arg(long, value_parser = clap::builder::PathBufValueParser::new().map(Box::new))]
        project_root: Option<Box<PathBuf>>,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Paste text and press Enter. Refused while the session waits for a human decision.
    Prompt {
        name: String,
        /// Prompt text; `-` reads standard input (up to 64 KiB).
        text: String,
    },
    /// Press allowed keys, including dialog answers.
    ///
    /// Escape, Enter, Tab, BTab, arrows, BSpace, Space, 0-9, y, n in order; r/f only on
    /// Codex's 'open in another app' dialog. Reports `was_blocked`; pasted text stays guarded.
    Keys {
        name: String,
        #[arg(required = true)]
        keys: Vec<String>,
    },
    /// Wait until the status is one of --until (default: anything but working or starting), or until
    /// --match TEXT shows on the screen.
    Wait {
        name: String,
        #[arg(long, conflicts_with = "matched")]
        until: Vec<String>,
        /// Wait until this text appears on the visible screen or 200 lines of scrollback.
        #[arg(long = "match", value_name = "TEXT")]
        matched: Option<String>,
        #[arg(long, default_value_t = 1_800_000)]
        timeout_ms: u64,
    },
    /// Print the last lines of the session's screen.
    Read {
        name: String,
        /// Default 40; 20 when an agent runs it.
        #[arg(long)]
        lines: Option<usize>,
    },
    /// Restart in the same conversation. Refused when blocked; when working unless --force;
    /// when the conversation ID is unknown unless --new.
    Restart {
        name: String,
        #[arg(long)]
        force: bool,
        /// Start a fresh conversation instead of resuming.
        #[arg(long)]
        new: bool,
    },
    /// Start again, in the same conversation, every session whose pane was lost (reboot).
    /// Sessions with an unknown conversation ID are skipped unless --new.
    /// On Herdr: one session by NAME or every resting one with --all; one JSON line per session.
    Restore {
        name: Option<String>,
        #[arg(long, conflicts_with = "name")]
        all: bool,
        #[arg(long)]
        new: bool,
        /// Herdr: leave the session's old pane in place beside the restored one (the next Herdr
        /// restart may relaunch the harness into it).
        #[arg(long)]
        keep_leftovers: bool,
    },
    /// Name of the caller's own session (from PCTL_AGENT_ID).
    Whoami,
    /// Start a stopped session in its saved conversation. Unknown conversation needs --new.
    Start {
        name: String,
        #[arg(long)]
        new: bool,
    },
    /// Unregister a session that has no run (refused while it has one).
    Remove {
        name: String,
    },
    /// Stop a settled session and unregister it in one step, a worktree session's folder to
    /// ~/.Trash. Refused while working or blocked; there is no --force. An agent caller closes
    /// across projects with an outcome, never itself. Prints the record that brings it back.
    Close {
        name: String,
        /// Why it was closed (at most 500 bytes). Kept in the record and in <state>/closed.jsonl.
        #[arg(long)]
        note: Option<String>,
        /// How the work ended: accepted, reworked, escalated or abandoned. Kept in the record.
        #[arg(long)]
        outcome: Option<String>,
        /// Herdr only: allow closing an unmanaged session.
        #[arg(long)]
        force: bool,
    },
    /// SessionStart hook: read the hook JSON on stdin and record the conversation ID.
    Hook {
        /// Record Claude readiness/activity events; never changes real hook settings.
        #[arg(long)]
        refresh_observe: bool,
    },
}
#[derive(Subcommand)]
enum SkillCmd {
    /// Install into this project's native OpenCode discovery path; never global.
    Install {
        #[arg(long)]
        project: String,
        /// Also copy CLI.md, the whole reference (about 165 KB: read it only on purpose).
        #[arg(long)]
        reference: bool,
    },
}
#[derive(Subcommand)]
enum HooksCmd {
    /// Run as a hook (`start`: SessionStart, `prompt`: UserPromptSubmit): reads the hook's JSON on
    /// stdin and prints at most one short line; nothing outside a PCTL session.
    Run { event: String },
    /// Put the two hooks into Claude Code's user settings (a person's command): guarded to run
    /// only inside a PCTL session; a second install changes nothing; the file before is kept.
    Install {
        /// Say what would change, write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Take PCTL's hooks out again; every other hook stays.
        #[arg(long)]
        remove: bool,
    },
}
#[derive(Subcommand)]
enum ClientCmd {
    List,
    Detach {
        #[arg(long)]
        client: String,
    },
}
fn print<T: serde::Serialize>(value: &T) -> Result<()> {
    let json = if std::io::stdout().is_terminal() {
        serde_json::to_string_pretty(value)?
    } else {
        serde_json::to_string(value)?
    };
    println!("{json}");
    Ok(())
}
/// What an agent reads of a document by default: the handle, the name, what it is, whether the
/// person has not opened it yet.
fn terse_doc(mut value: serde_json::Value) -> serde_json::Value {
    if let Some(row) = value.as_object_mut() {
        row.retain(|key, _| {
            matches!(
                key.as_str(),
                "id" | "path" | "title" | "kind" | "new" | "url"
            )
        });
    }
    value
}
/// What an agent reads by default: who, where, what state. `--full` gives the rest.
fn terse_session(mut value: serde_json::Value) -> serde_json::Value {
    if let Some(row) = value.as_object_mut() {
        row.retain(|key, _| {
            matches!(
                key.as_str(),
                "name" | "project" | "harness" | "status" | "idle_hours"
            )
        });
    }
    value
}
fn lean_session(mut value: serde_json::Value) -> serde_json::Value {
    if let Some(row) = value.as_object_mut() {
        row.retain(|key, _| {
            matches!(
                key.as_str(),
                "name"
                    | "project"
                    | "cwd"
                    | "harness"
                    | "conversation"
                    | "process"
                    | "status"
                    | "run_id"
                    | "foreground"
                    | "idle_hours"
                    | "matched"
            )
        });
    }
    value
}
/// Read a bounded UTF-8 message without putting its contents in subprocess arguments.
fn input_text(text: String, cap: usize) -> Result<String> {
    if text != "-" {
        return Ok(text);
    }
    use std::io::Read;
    let mut text = String::new();
    std::io::stdin()
        .take(cap as u64 + 1)
        .read_to_string(&mut text)?;
    anyhow::ensure!(text.len() <= cap, "stdin text exceeds {cap} bytes");
    Ok(text)
}
/// The note for `pctl feedback`: the argument, `--file`, or standard input for `-`.
fn feedback_text(text: Option<String>, file: Option<PathBuf>) -> Result<String> {
    use std::io::Read;
    let stdin = || {
        let mut s = String::new();
        let _ = std::io::stdin()
            .take(pctl::feedback::MAX_TEXT as u64 + 1)
            .read_to_string(&mut s);
        s
    };
    match (text, file) {
        (Some(t), _) if t == "-" => Ok(stdin()),
        (Some(t), _) => Ok(t),
        (None, Some(f)) if f.as_os_str() == "-" => Ok(stdin()),
        (None, Some(f)) => Ok(std::fs::read_to_string(f)?),
        (None, None) => anyhow::bail!(
            "usage: pctl feedback <text> | --file <path> | - (standard input) | --list [--json] | --done <file> [--note <text>]"
        ),
    }
}
/// The default state directory, the same one `run` uses.
fn default_state() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/state/pctl")
}
/// The state a failed command was using.
fn failed_state(argv: &[String]) -> PathBuf {
    Args::parse_from(argv).state.unwrap_or_else(default_state)
}
/// The failure-log command path, retaining the messaging audit name; never its arguments.
fn command_path(argv: &[String]) -> String {
    let matches = <Args as clap::CommandFactory>::command().get_matches_from(argv);
    let mut path = Vec::new();
    let mut current = &matches;
    while let Some((name, sub)) = current.subcommand() {
        path.push(if name == "msg" { "tell" } else { name });
        current = sub;
    }
    path.join(" ")
}
/// `pctl --host <ssh-target> ARGS...` runs `PCTL_REMOTE_BIN ARGS...` (default `pctl`) on that
/// computer over the user's existing ssh setup. Paths in ARGS are the remote host's paths.
/// `pctl --machine <label> ARGS...` is the same with the ssh target saved by `pctl machine add`.
/// With a terminal on both ends ssh gets `-t`, so `pctl --machine host-a` alone opens host-a's app here.
fn remote(argv: &[String]) -> Option<i32> {
    let (at, saved) = match argv.iter().position(|a| a == "--host") {
        Some(i) => (i, false),
        None => (argv.iter().position(|a| a == "--machine")?, true),
    };
    let target = if saved {
        match argv.get(at + 1).map(|label| pctl::machine::resolve(label)) {
            Some(Ok(target)) => target,
            Some(Err(e)) => return Some(fail(&format!("{e:#}"))),
            None => return Some(fail("--machine needs a saved machine label")),
        }
    } else {
        match argv.get(at + 1).filter(|h| !h.starts_with('-')) {
            Some(host) => host.clone(),
            None => return Some(fail("--host needs an ssh target")),
        }
    };
    let bin = std::env::var("PCTL_REMOTE_BIN").unwrap_or_else(|_| "pctl".into());
    let rest = argv[1..at].iter().chain(&argv[at + 2..]);
    let line = std::iter::once(&bin)
        .chain(rest)
        .map(|a| pctl::shell_quote(a))
        .collect::<Vec<_>>()
        .join(" ");
    let mut ssh = pctl::child_command(pctl::bridge::env_ssh());
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        ssh.arg("-t");
    }
    let status = ssh
        .args(["-o", "BatchMode=yes", "--", &target, &line])
        .status();
    Some(match status {
        Ok(s) => s.code().unwrap_or(2),
        Err(e) => fail(&format!("ssh: {e}")),
    })
}
/// `pctl session add … --host auto --project P`: the computer for the new session, among this one
/// (when its registry holds P) and the saved machines that hold P, by free heavy-job slots when
/// every one says them, else by the lowest load per core; a tie stays here (`machine::pick`). One
/// line on stderr says where and why, then the add runs there (`--host`) or here.
fn host_auto(argv: &[String]) -> Option<i32> {
    let at = argv
        .iter()
        .position(|a| a == "--host")
        .filter(|i| argv.get(i + 1).is_some_and(|h| h == "auto"))?;
    let rest: Vec<String> = argv[..at].iter().chain(&argv[at + 2..]).cloned().collect();
    if after_options(&rest).is_none_or(|w| w.get(..2) != Some(&["session", "add"][..])) {
        return Some(fail("--host auto is for session add"));
    }
    let Some(project) = rest
        .iter()
        .position(|a| a == "--project")
        .and_then(|i| rest.get(i + 1))
    else {
        return Some(fail(
            "--host auto needs --project: the computer is chosen among those that hold it",
        ));
    };
    let state = argv
        .iter()
        .position(|a| a == "--state")
        .and_then(|i| argv.get(i + 1))
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("PCTL_STATE").map(PathBuf::from))
        .unwrap_or_else(default_state);
    let here = pctl::Core::new(state, "tmux".into())
        .and_then(|c| c.registry())
        .is_ok_and(|r| r.projects.iter().any(|p| &p.name == project));
    let pctl::machine::Holders {
        machines: holders,
        errors,
    } = match pctl::machine::holders(project) {
        Ok(rows) => rows,
        Err(e) => return Some(fail(&format!("{e:#}"))),
    };
    let mut there: Vec<_> = holders
        .iter()
        .map(|(m, load)| (m.label.clone(), load.clone()))
        .collect();
    let (to, why) = if here {
        pctl::machine::pick(&pctl::machine::host_load(), &there)
    } else if there.is_empty() {
        if !errors.is_empty() {
            return Some(fail(&errors.join("; ")));
        }
        return Some(fail(&format!(
            "no computer here or saved holds project {project}"
        )));
    } else {
        let (first, load) = there.remove(0);
        let (to, why) = pctl::machine::pick(&load, &there);
        (Some(to.unwrap_or(first)), why)
    };
    for error in errors {
        eprintln!("Machines: {error}");
    }
    eprintln!(
        "placed on {}: {why}",
        to.as_deref().unwrap_or(&pctl::bridge::hostname())
    );
    Some(match to {
        Some(label) => {
            let target = &holders
                .iter()
                .find(|(m, _)| m.label == label)
                .expect("placement chooses a queried saved machine")
                .0
                .target;
            // This computer's state and tmux are not the other's.
            let mut forward = vec![rest[0].clone(), "--host".into(), target.clone()];
            let mut words = rest[1..].iter();
            while let Some(w) = words.next() {
                if matches!(w.as_str(), "--state" | "--tmux") {
                    words.next();
                } else {
                    forward.push(w.clone());
                }
            }
            remote(&forward).unwrap_or(2)
        }
        None => std::env::current_exe()
            .and_then(|exe| pctl::child_command(exe).args(&rest[1..]).status())
            .map_or_else(|e| fail(&format!("pctl: {e}")), |s| s.code().unwrap_or(2)),
    })
}
fn fail(error: &str) -> i32 {
    eprintln!(
        "{}",
        json!({"schema_version":1,"ok":false,"error":error,"error_code":pctl::error_code(error)})
    );
    2
}
/// The words after the global options (`--state X --tmux X --theme X`), or None for an option
/// this does not know.
fn after_options(argv: &[String]) -> Option<Vec<&str>> {
    let mut rest = argv.iter().skip(1).map(String::as_str);
    let mut words = vec![];
    while let Some(word) = rest.next() {
        match word {
            "--state" | "--tmux" | "--theme" if words.is_empty() => {
                rest.next()?;
            }
            w if w.starts_with("--") && words.is_empty() => return None,
            w => words.push(w),
        }
    }
    Some(words)
}
fn removed_tell_command(argv: &[String]) -> bool {
    let mut args = argv.iter().skip(1).map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--state" | "--tmux" | "--theme" | "--host" | "--machine" => {
                if args.next().is_none() {
                    return false;
                }
            }
            option
                if ["--state=", "--tmux=", "--theme=", "--host=", "--machine="]
                    .iter()
                    .any(|prefix| option.starts_with(prefix)) => {}
            "tell" => return true,
            _ => return false,
        }
    }
    false
}
fn main() {
    let mut argv: Vec<String> = std::env::args().collect();
    if argv.get(1).is_some_and(|a| a == "herdr") {
        if argv.get(2).is_some_and(|a| a == "launch-shell") {
            std::process::exit(if argv.len() >= 5 {
                pctl::poh::launch::shell::run(
                    std::path::Path::new(&argv[3]),
                    std::path::Path::new(&argv[4]),
                    &argv[5..],
                )
            } else {
                2
            });
        }
        if argv.get(2).is_some_and(|a| a == "launch-argv") {
            std::process::exit(if argv.len() == 4 {
                pctl::poh::launch::resolve_argv(&argv[3])
            } else {
                2
            });
        }
    }
    let _ = pctl::build::own_executable();
    // Installed as `msg` too (a link beside pctl): the agents' message command, in its own words.
    if argv
        .first()
        .and_then(|a| std::path::Path::new(a).file_name())
        .is_some_and(|n| n == "msg")
    {
        argv[0] = "pctl".into();
        argv.insert(1, "msg".into());
    }
    // The launch shell inside a new Herdr pane: nothing else runs, nothing is created or flushed.
    if argv.get(1).is_some_and(|a| a == "herdr") && argv.get(2).is_some_and(|a| a == "launch") {
        std::process::exit(match argv.get(3) {
            Some(ticket) if argv.len() == 4 => pctl::poh::launch::resolve(ticket),
            _ => 2,
        })
    }
    if removed_tell_command(&argv) {
        eprintln!("use `msg <to> <text>`");
        std::process::exit(2);
    }
    // The child of a PDF in a cell: one page to stdout, before anything of the state is touched.
    if argv.get(1).is_some_and(|a| a == "__pdf-render") {
        std::process::exit(pctl::app::pdf::child(&argv[2..]))
    }
    if argv.get(1).is_some_and(|a| a == "__pdf-text") {
        std::process::exit(pctl::app::pdf::text_child(&argv[2..]))
    }
    if let Some(code) = host_auto(&argv) {
        std::process::exit(code)
    }
    if let Some(code) = remote(&argv) {
        std::process::exit(code)
    }
    // `pctl help` lists the topics, `pctl help <topic>` prints one; any other word is clap's own
    // help for that command.
    if let Some(rest) = after_options(&argv).filter(|r| r.first().is_some_and(|a| *a == "help")) {
        match rest.get(1).copied() {
            None => return print!("{}", pctl::help::list()),
            Some(t)
                if rest.len() == 2
                    && let Some(text) = pctl::help::topic(t) =>
            {
                return print!("{text}");
            }
            Some(_) => {}
        }
    }
    // Claude Code reads hook exit 2 as "block" (tool denied, prompt erased); a failing observer exits 1.
    let hook = argv.windows(2).any(|w| w == ["session", "hook"]);
    if hook && let Err(e) = Args::try_parse_from(&argv) {
        let _ = e.print();
        std::process::exit(1)
    }
    let matches = Args::command().get_matches_from(&argv);
    let args = Args::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    if matches.value_source("state") == Some(ValueSource::CommandLine)
        && let Err(error) = check_poh_state(&args)
    {
        // An isolation refusal must not create even the usual failure-feedback log.
        std::process::exit(fail(&format!("{error:#}")));
    }
    if let Err(e) = run(args) {
        let message = format!("{e:#}");
        let mut out = json!({"schema_version":1,"ok":false,"error":message,"error_code":pctl::error_code(&message)});
        // A failed command leaves its reason (never its arguments) for `pctl feedback`, and an
        // agent caller gets the pointer in the same JSON object. A hook stays quiet: no line in
        // the log and no hint. `find` is read-only, failing included: it leaves no line either.
        let command = command_path(&argv);
        if !hook
            && command != "find"
            && let Some(hint) =
                pctl::feedback::note_failure(&failed_state(&argv), &command, 2, &message)
        {
            out["hint"] = json!(hint);
        }
        eprintln!("{out}");
        std::process::exit(if hook { 1 } else { 2 })
    }
}
fn check_poh_state(args: &Args) -> Result<()> {
    let uses_ledger = match &args.cmd {
        Some(Cmd::Task { .. } | Cmd::Inbox(_)) => true,
        Some(Cmd::Project { cmd }) => match cmd {
            ProjectCmd::Root { .. } => true,
            ProjectCmd::Main { .. }
            | ProjectCmd::Add { .. }
            | ProjectCmd::List
            | ProjectCmd::Remove { .. }
            | ProjectCmd::Rename { .. } => pctl::herdr_runtime()?,
        },
        _ => false,
    };
    if uses_ledger {
        pctl::poh::check_explicit_state(args.state.as_deref().expect("explicit state"))?;
    }
    Ok(())
}
/// `pctl upgrade check`: print the answer and exit (0 nothing older runs, 1 something does, 3 the
/// check could not tell, with a JSON document on stdout under `--json` either way).
fn upgrade_check(state: &std::path::Path, explicit: bool, json: bool) -> ! {
    match pctl::upgrade::check(state, explicit) {
        Ok((report, ok)) => {
            if json {
                let _ = print(&report);
            } else {
                for line in pctl::upgrade::lines(&report) {
                    println!("{line}");
                }
                if ok {
                    eprintln!(
                        "upgrade check: nothing running is older than {}",
                        report["first_tolerant"].as_str().unwrap_or("?")
                    );
                } else {
                    eprintln!(
                        "upgrade check: inspect the WAIT processes with their inspect commands; finish their work or use their end commands before replacing the binary. Discovery uses recorded identity and links to the installed path; manually made hard links or renamed copies can be missed"
                    );
                }
            }
            std::process::exit(if ok { 0 } else { 1 })
        }
        Err(failure) => {
            if json {
                println!(
                    "{}",
                    json!({"schema_version":1,"ok":false,"error_code":failure.code,"error":failure.message})
                );
            } else {
                eprintln!("upgrade check: {}: {}", failure.code, failure.message);
            }
            std::process::exit(3)
        }
    }
}
fn run(mut args: Args) -> Result<()> {
    let state = args.state.clone().unwrap_or_else(default_state);
    let tmux = args.tmux.clone().unwrap_or_else(|| {
        let brew = PathBuf::from("/opt/homebrew/bin/tmux");
        let on_path = std::env::var_os("PATH")
            .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("tmux").is_file()));
        if !on_path && brew.is_file() {
            brew
        } else {
            PathBuf::from("tmux")
        }
    });
    let Some(cmd) = args.cmd.take() else {
        // A person typed `pctl` alone: open the app. Agents and scripts have no
        // terminal and keep getting the usage error.
        if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
            <Args as clap::CommandFactory>::command()
                .error(
                    clap::error::ErrorKind::MissingSubcommand,
                    "a command is required; `pctl` alone opens the workspace only on an interactive terminal",
                )
                .exit();
        }
        if std::env::var_os("PCTL_RESUMED").is_some() {
            pctl::reap_inherited_children(std::time::Duration::from_secs(30));
        }
        let unopened = Core {
            state,
            tmux,
            allow_shell_creation: true,
        };
        if let Err(e) = pctl::app::preflight(&unopened) {
            eprintln!("pctl: {e:#}");
            std::process::exit(1);
        }
        let core = Core::new(unopened.state, unopened.tmux)?;
        if let Some(theme) = args.theme {
            core.set_theme(theme)?;
        }
        pctl::update::IN_BACKGROUND.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Err(e) = pctl::app::run(&core) {
            // Its window may be closed: a failed write is not a panic.
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "pctl: {e:#}");
            std::process::exit(1);
        }
        return Ok(());
    };
    if matches!(cmd, Cmd::HerdrQueueFlush) {
        anyhow::ensure!(
            std::env::var("PCTL_HERDR_FLUSH").as_deref() == Ok("1"),
            "internal Herdr queue worker requires its dispatch context"
        );
        return pctl::tell::run_herdr_queue_flush();
    }
    // Read-only and before anything is created or flushed: not even the state folder.
    if let Cmd::Upgrade {
        cmd: UpgradeCmd::Check { json },
    } = &cmd
    {
        upgrade_check(&state, args.state.is_some(), *json);
    }
    if let Cmd::Herdr { cmd } = &cmd {
        match cmd {
            HerdrCmd::Launch { .. } => unreachable!("launch precedes argument parsing"),
            HerdrCmd::Shell {
                cmd: HerdrShellCmd::Install { path, shell },
            } => {
                let out = pctl::poh::launch::install(path.as_deref(), shell.as_deref())?;
                eprintln!(
                    "put this in Herdr's config.toml under [terminal], then run `herdr server reload-config`: {}",
                    out["line"].as_str().unwrap_or_default()
                );
                return print(&out);
            }
            HerdrCmd::Check => {
                let out = pctl::poh::launch::check(&pctl::poh::client::Client::from_env()?)?;
                print(&out)?;
                if out["ok"] != true {
                    eprintln!("{}", out["problem"].as_str().unwrap_or_default());
                    std::process::exit(1);
                }
                return Ok(());
            }
        }
    }
    pctl::tell::flush_herdr_messages()?;
    if let Cmd::Project {
        cmd: ProjectCmd::Root { project, dir },
    } = &cmd
    {
        let herdr = pctl::herdr_runtime()?;
        let registered = pctl::poh::projects::registry()?["projects"]
            .as_array()
            .is_some_and(|ps| {
                ps.iter()
                    .any(|p| p["name"] == *project || p["id"] == *project)
            });
        if !herdr
            && registered
            && let Some(folder) = dir
        {
            let core = Core::new(state.clone(), tmux.clone())?;
            return print(
                &do_action(
                    &core,
                    &Actor::from_env(&core),
                    Action::ProjectRoot {
                        project: project.clone(),
                        folder: folder.clone(),
                    },
                )
                .into_result()?,
            );
        }
        let value = pctl::poh::projects::root(project, dir.as_deref(), herdr, || {
            if registered && let Some(folder) = dir {
                Core::new(state.clone(), tmux.clone())?.set_project_root(project, folder)?;
            }
            Ok(())
        })?;
        return print(&value);
    }
    if let Cmd::Project {
        cmd:
            ProjectCmd::Main {
                project,
                session,
                predecessor_conversation,
                predecessor_memory,
            },
    } = &cmd
        && pctl::herdr_runtime()?
    {
        return print(&pctl::poh::Sessions::from_env()?.main(
            project,
            session.as_deref(),
            predecessor_conversation.as_deref(),
            predecessor_memory.as_deref(),
        )?);
    }
    if let Cmd::Task { cmd } = &cmd {
        return pctl::poh::command::execute(cmd, pctl::herdr_runtime()?);
    }
    if let Cmd::Inbox(options) = &cmd {
        return pctl::poh::inbox::execute(options, pctl::herdr_runtime()?);
    }
    if std::env::var_os("PCTL_RUN").is_some()
        && matches!(
            &cmd,
            Cmd::Hook { .. }
                | Cmd::Hooks {
                    cmd: HooksCmd::Run { .. }
                }
                | Cmd::Session {
                    cmd: SessionCmd::Hook { .. }
                }
        )
    {
        return Ok(());
    }
    if matches!(&cmd, Cmd::Session { .. } | Cmd::Hook { .. })
        && !matches!(
            &cmd,
            Cmd::Session {
                cmd: SessionCmd::List {
                    all_runtimes: true,
                    ..
                }
            }
        )
        && pctl::herdr_runtime()?
    {
        return run_herdr(&cmd);
    }
    if let Cmd::Worker { label, tick_ms } = &cmd {
        return pctl::worker(label, *tick_ms);
    }
    // Read-only unless --install: no Core, no state folder, and no Herdr server needed.
    if let Cmd::Keys {
        check,
        install,
        config,
        defaults,
        json,
    } = &cmd
    {
        let code = pctl::poh::keys::run(&pctl::poh::keys::Options {
            check: *check,
            install: *install,
            config: config.as_deref(),
            defaults: defaults.as_deref(),
            json: *json,
        })?;
        if code != 0 {
            use std::io::Write as _;
            let _ = std::io::stdout().flush();
            std::process::exit(i32::from(code));
        }
        return Ok(());
    }
    // Read-only: no Core, which would create the state folder and its registry.
    if let Cmd::Find {
        words,
        project,
        all_projects,
        limit,
        tools,
        since,
    } = &cmd
    {
        let query = pctl::find::Query {
            words: words.clone(),
            project: project.clone(),
            all_projects: *all_projects,
            limit: limit.unwrap_or(if pctl::agent_is_calling() {
                pctl::find::AGENT_LIMIT
            } else {
                pctl::find::DEFAULT_LIMIT
            }),
            tools: *tools,
            since_days: *since,
        };
        return print(&pctl::find::find(&state, &query)?);
    }
    // Read-only, like `find`: no Core, no state folder made.
    if let Cmd::Recall {
        words,
        limit,
        deep,
        project,
        json,
    } = &cmd
    {
        let found = pctl::notes::recall(
            &state,
            &pctl::notes::Recall {
                words: words.clone(),
                limit: *limit,
                deep: *deep,
                project: project.clone(),
                bytes: pctl::notes::RECALL_BYTES,
            },
        )?;
        if *json {
            return print(&pctl::notes::recall_json(&found));
        }
        print!("{}", pctl::notes::render(&found, pctl::notes::RECALL_BYTES));
        return Ok(());
    }
    if matches!(&cmd, Cmd::Team { .. }) {
        pctl::orchestration::preflight(&Core {
            state: state.clone(),
            tmux: tmux.clone(),
            allow_shell_creation: true,
        })?;
    }
    let bound = match &cmd {
        Cmd::Team { cmd } => pctl::orchestration::requires_context(cmd),
        _ => false,
    };
    let core = if bound {
        anyhow::ensure!(
            args.theme.is_none(),
            "unsupported: --theme is not permitted on context-bound workflow commands; use the explicit operator theme command"
        );
        pctl::orchestration::open_bound_core(state, tmux)?
    } else {
        Core::new(state, tmux)?
    };
    if let Some(theme) = args.theme {
        core.set_theme(theme)?;
    }
    match cmd {
        Cmd::Jobs { cmd } => print(&core.jobs_command(cmd)?)?,
        Cmd::Theme {
            name,
            new,
            from,
            list,
        } => {
            use pctl::theme::{ThemeName, custom};
            if let Some(n) = new {
                let path = custom::create(&n, from.unwrap_or_default())?;
                print(
                    &json!({"created": path, "next": "edit the colours, then pick it from ◐ Theme in pctl"}),
                )?;
            } else if list {
                let (mine, warnings) = custom::load_all();
                print(&json!({
                    "built_in": ThemeName::ALL.iter().map(|t| json!({"name": t.name(), "about": t.about()})).collect::<Vec<_>>(),
                    "yours": mine.iter().map(|c| json!({"name": c.name, "about": c.about})).collect::<Vec<_>>(),
                    "folder": custom::dir(),
                    "warnings": warnings,
                }))?;
            } else {
                if let Some(theme) = name {
                    core.set_theme(theme)?;
                }
                print(
                    &json!({"theme": core.theme()?, "config": core.state.join("appearance.json")}),
                )?;
            }
        }
        Cmd::Task { .. } | Cmd::Inbox(_) => unreachable!("ledger dispatch precedes tmux Core"),
        Cmd::Doctor => print(&core.doctor())?,
        Cmd::Upgrade { .. } => unreachable!("upgrade check precedes the Core"),
        Cmd::HerdrQueueFlush => unreachable!("queue flush precedes runtime dispatch"),
        Cmd::Herdr { .. } => unreachable!("herdr commands precede the Core"),
        Cmd::Hook { .. } => anyhow::bail!("pctl hook requires the Herdr runtime"),
        Cmd::Team { cmd } => print(&pctl::orchestration::run(&core, cmd)?)?,
        Cmd::Machine { cmd } => print(&match cmd {
            MachineCmd::Add { label, ssh_target } => pctl::machine::add(&label, &ssh_target)?,
            MachineCmd::List => pctl::machine::list()?,
            MachineCmd::Status => pctl::machine::status()?,
            MachineCmd::Remove { label } => pctl::machine::remove(&label)?,
            MachineCmd::Rename { old, new } => pctl::machine::rename(&old, &new)?,
            MachineCmd::Enable { label } => pctl::machine::set_enabled(&label, true)?,
            MachineCmd::Disable { label } => pctl::machine::set_enabled(&label, false)?,
            MachineCmd::Id { new } => {
                if new {
                    core.new_machine_id()?;
                }
                json!({"machine_id": core.machine_id()?})
            }
        })?,
        Cmd::StallNotice { name } => print(&pctl::tellq::stall_notice(&core, &name)?)?,
        Cmd::DeliverHeld {
            name,
            run,
            lock_fd,
            caller_binary,
        } => pctl::tellq::deliver_held(&core, &name, &run, lock_fd, &caller_binary)?,
        Cmd::Bridge => {
            let _ = core.migrate_project_roots();
            pctl::update::IN_BACKGROUND.store(true, std::sync::atomic::Ordering::Relaxed);
            pctl::bridge::run(&core)?
        }
        Cmd::Project { cmd } => match cmd {
            ProjectCmd::Main {
                project, session, ..
            } => {
                let Some(session) = session else {
                    print(&core.project_main_view(&project)?)?;
                    return Ok(());
                };
                print(
                    &do_action(
                        &core,
                        &Actor::from_env(&core),
                        Action::SetMain { project, session },
                    )
                    .into_result()?,
                )?;
            }
            ProjectCmd::Add { name, root } => print(
                &do_action(
                    &core,
                    &Actor::from_env(&core),
                    Action::ProjectAdd { name, root },
                )
                .into_result()?,
            )?,
            ProjectCmd::List => {
                let r = core.registry()?;
                let projects: Vec<_> = r
                    .projects
                    .iter()
                    .map(|p| {
                        let mut row = json!(p);
                        row["gone"] = json!(r.project_gone(p));
                        row
                    })
                    .collect();
                print(&projects)?;
            }
            ProjectCmd::Remove { project } => print(
                &do_action(
                    &core,
                    &Actor::from_env(&core),
                    Action::ProjectRemove {
                        project,
                        sessions: None,
                    },
                )
                .into_result()?,
            )?,
            ProjectCmd::Rename { project, name } => print(
                &do_action(
                    &core,
                    &Actor::from_env(&core),
                    Action::ProjectRename { project, name },
                )
                .into_result()?,
            )?,
            ProjectCmd::Root { .. } => unreachable!("project root precedes runtime dispatch"),
        },
        Cmd::Agent { cmd } => match cmd {
            AgentCmd::Add {
                project,
                name,
                cwd,
                adapter,
                argv,
            } => print(&core.register_agent(&project, &name, &cwd, argv, &adapter)?)?,
            AgentCmd::Edit {
                agent,
                name,
                cwd,
                adapter,
                argv,
            } => {
                // A new name alone is a rename, which a running session takes too.
                let r = core.registry()?;
                let same = r.agents.iter().find(|a| a.id == agent).is_some_and(|a| {
                    std::fs::canonicalize(&cwd).is_ok_and(|c| c.to_string_lossy() == a.cwd)
                        && a.argv == argv
                        && a.adapter == adapter
                });
                drop(r);
                let mut harness_name = None;
                let (edited, cleared) = if same {
                    let renamed = do_action(
                        &core,
                        &Actor::from_env(&core),
                        Action::SessionRename {
                            target: agent.clone(),
                            name,
                        },
                    )
                    .into_result()?;
                    harness_name = Some(renamed["harness_name"].clone());
                    let r = core.registry()?;
                    let a = r.agents.iter().find(|a| a.id == agent);
                    (a.context("agent not found")?.clone(), false)
                } else {
                    core.update_agent(&agent, &name, &cwd, argv, &adapter)?
                };
                let mut out = serde_json::to_value(&edited)?;
                out["conversation"] = json!(edited.conversation);
                out["conversation_cleared"] = json!(cleared);
                if let Some(result) = harness_name {
                    out["harness_name"] = result;
                }
                print(&out)?;
            }
            AgentCmd::ConfigureInput { agent, mode } => {
                core.configure_input(&agent, &mode)?;
                print(&json!({"ok":true,"input_mode":mode}))?;
            }
            AgentCmd::Identity => print(&core.identity()?)?,
            AgentCmd::Report {
                agent,
                expected_run,
                status,
                summary,
                ttl_seconds,
            } => print(&core.report_status(
                &agent,
                &expected_run,
                &status,
                &summary,
                ttl_seconds,
            )?)?,
            AgentCmd::Interrupt {
                agent,
                expected_run,
            } => {
                do_action(
                    &core,
                    &Actor::from_env(&core),
                    Action::Interrupt {
                        target: agent,
                        run: expected_run,
                    },
                )
                .into_result()?;
                print(
                    &json!({"ok":true,"result":"ctrl_c_key_delivered; interruption unverified"}),
                )?;
            }
            AgentCmd::List => print(&core.snapshot()?)?,
            AgentCmd::Inspect { agent } => print(
                &core
                    .snapshot()?
                    .agents
                    .into_iter()
                    .find(|a| a.agent.id == agent)
                    .context("agent not found")?,
            )?,
            AgentCmd::Start { agent } => print(
                &do_action(
                    &core,
                    &Actor::from_env(&core),
                    Action::SessionStart {
                        target: agent,
                        new: false,
                        immediate: true,
                    },
                )
                .into_result()?,
            )?,
            AgentCmd::Focus {
                agent,
                expected_run,
            } => {
                core.focus(&agent, &expected_run)?;
                print(&json!({"ok":true}))?
            }
            AgentCmd::Terminate {
                agent,
                expected_run,
            } => {
                do_action(
                    &core,
                    &Actor::from_env(&core),
                    Action::SessionStop {
                        target: agent,
                        run: Some(expected_run),
                    },
                )
                .into_result()?;
                print(
                    &json!({"ok":true,"result":"pane_removed; external descendants not guaranteed"}),
                )?
            }
            AgentCmd::Restart {
                agent,
                expected_run,
            } => print(
                &do_action(
                    &core,
                    &Actor::from_env(&core),
                    Action::SessionRestart {
                        target: agent,
                        force: false,
                        new: false,
                        run: Some(expected_run),
                        immediate: true,
                    },
                )
                .into_result()?,
            )?,
        },
        Cmd::Layout { cmd } => {
            match cmd {
                LayoutCmd::Tidy { project } => {
                    return print(&core.layout_tidy(project.as_deref())?);
                }
                LayoutCmd::Pair {
                    agent,
                    expected_run,
                    with_agent,
                    with_run,
                } => core.pair(&agent, &expected_run, &with_agent, &with_run)?,
                LayoutCmd::Split {
                    agent,
                    expected_run,
                } => core.split(&agent, &expected_run)?,
                LayoutCmd::Zoom {
                    agent,
                    expected_run,
                } => core.zoom(&agent, &expected_run)?,
            };
            print(&json!({"ok":true}))?
        }
        Cmd::Input { cmd } => match cmd {
            InputCmd::Draft {
                agent,
                expected_run,
                from_file,
            } => {
                core.save_draft(&agent, &expected_run, &std::fs::read_to_string(from_file)?)?;
                print(&json!({"ok":true,"result":"stored locally; nothing sent"}))?
            }
            InputCmd::ReadDraft {
                agent,
                expected_run,
            } => print(&json!({"ok":true,"text":core.load_draft(&agent, &expected_run)?}))?,
            InputCmd::Paste {
                agent,
                expected_run,
                text,
            } => {
                do_action(
                    &core,
                    &Actor::from_env(&core),
                    Action::Paste {
                        target: agent,
                        run: Some(expected_run),
                        text,
                        via: None,
                    },
                )
                .into_result()?;
                print(
                    &json!({"ok":true,"result":"text_delivered; no_enter; acceptance unverified"}),
                )?;
            }
            InputCmd::Submit {
                agent,
                expected_run,
            } => {
                let submit = Action::Submit {
                    agent,
                    run: expected_run,
                };
                print(&do_action(&core, &Actor::from_env(&core), submit).into_result()?)?;
            }
            InputCmd::SendFixture {
                agent,
                expected_run,
                text,
            } => {
                core.send_synthetic(&agent, &expected_run, &text)?;
                print(&json!({"ok":true,"result":"input_delivered; acceptance unverified"}))?
            }
        },
        Cmd::Session { cmd } => match cmd {
            SessionCmd::Refresh {
                name,
                idle,
                dry_run,
            } => {
                if dry_run {
                    print(&core.session_refresh_idle_dry_run()?)?;
                } else if idle {
                    print(&core.session_refresh_idle()?)?;
                } else {
                    print(
                        &core.session_refresh(name.as_deref().context("session name required")?)?,
                    )?;
                }
            }
            SessionCmd::Protect { name, off } => print(&core.session_protect(&name, off)?)?,
            SessionCmd::List {
                full,
                all_runtimes,
                project,
                name,
                status,
                idle_since,
            } => {
                let mut listed = match idle_since {
                    Some(_) => core.session_list_quiet()?,
                    None => core.session_list()?,
                };
                if all_runtimes {
                    for row in &mut listed {
                        row["runtime"] = json!("tmux");
                    }
                    listed.extend(pctl::poh::Sessions::list_if_running()?.into_iter().map(
                        |mut row| {
                            row["runtime"] = json!("herdr");
                            row
                        },
                    ));
                }
                let rows: Vec<_> = listed
                    .into_iter()
                    .filter_map(|mut row| {
                        let Some(h) = idle_since else {
                            return Some(row);
                        };
                        let quiet = row["quiet_secs"].as_u64()?;
                        let done = matches!(row["status"].as_str(), Some("idle" | "exited"));
                        let long = quiet as f64 >= h * 3600.0;
                        (done && long && row["viewer"] != true).then(|| {
                            row["idle_hours"] = json!((quiet as f64 / 360.0).round() / 10.0);
                            row
                        })
                    })
                    .filter(|row| {
                        project
                            .as_deref()
                            .is_none_or(|v| row["project"].as_str() == Some(v))
                            && name
                                .as_deref()
                                .is_none_or(|v| row["name"].as_str() == Some(v))
                            && status
                                .as_deref()
                                .is_none_or(|v| row["status"].as_str() == Some(v))
                    })
                    .map(
                        |row| match (full || all_runtimes, pctl::agent_is_calling()) {
                            (true, _) => row,
                            (false, true) => terse_session(row),
                            (false, false) => lean_session(row),
                        },
                    )
                    .collect();
                print(&rows)?;
            }
            SessionCmd::Rename { name, new_name } => print(
                &do_action(
                    &core,
                    &Actor::from_env(&core),
                    Action::SessionRename {
                        target: name,
                        name: new_name,
                    },
                )
                .into_result()?,
            )?,
            SessionCmd::Explain { name } => print(&core.session_explain(&name)?)?,
            SessionCmd::Get { name } => {
                let mut v = core.session_get(&name)?;
                pctl::tellq::after_read(&core, &mut v);
                print(&v)?
            }
            SessionCmd::Add {
                name,
                cwd,
                project,
                conversation,
                worktree,
                base,
                model,
                task,
                read,
                memory,
                start_timeout: _,
                project_root: _,
                argv,
            } => {
                let _admission = pctl::poh::projects::name_lock(&name)?;
                anyhow::ensure!(
                    !pctl::poh::roster::Log::new(pctl::poh::roster::path()?)
                        .read()?
                        .entries
                        .get(&name)
                        .is_some_and(|e| e.closed.is_none()),
                    "session name already registered on Herdr"
                );
                print(
                    &core.session_add(
                        &name,
                        &cwd,
                        project.as_deref(),
                        argv,
                        conversation.as_deref(),
                        worktree.as_deref().map(|b| (b, base.as_deref())),
                        model.as_deref(),
                        (task.is_some() || !read.is_empty())
                            .then_some((task.as_deref(), read.as_slice())),
                        memory.as_deref(),
                    )?,
                )?;
                core.layout_auto_all();
            }
            SessionCmd::Prompt { name, text } => {
                print(&core.session_prompt(&name, &input_text(text, 64 * 1024)?)?)?
            }
            SessionCmd::Keys { name, keys } => print(
                &do_action(
                    &core,
                    &Actor::from_env(&core),
                    Action::Keys {
                        target: name,
                        run: None,
                        keys: keys.into_iter().map(|k| (false, k)).collect(),
                        via: None,
                        shell: false,
                        seen: None,
                    },
                )
                .into_result()?,
            )?,
            SessionCmd::Wait {
                name,
                until,
                matched,
                timeout_ms,
            } => {
                let mut v = core.session_wait(
                    &name,
                    &until,
                    std::time::Duration::from_millis(timeout_ms),
                    matched.as_deref(),
                )?;
                pctl::tellq::after_read(&core, &mut v);
                print(&lean_session(v))?
            }
            SessionCmd::Read { name, lines } => {
                let lines = lines.unwrap_or(if pctl::agent_is_calling() { 20 } else { 40 });
                println!("{}", core.session_read(&name, lines)?)
            }
            SessionCmd::Restart { name, force, new } => print(
                &do_action(
                    &core,
                    &Actor::from_env(&core),
                    Action::SessionRestart {
                        target: name,
                        force,
                        new,
                        run: None,
                        immediate: false,
                    },
                )
                .into_result()?,
            )?,
            SessionCmd::Restore {
                name,
                all: _,
                new,
                keep_leftovers,
            } => {
                anyhow::ensure!(
                    !keep_leftovers,
                    "--keep-leftovers is a Herdr restore option"
                );
                anyhow::ensure!(
                    name.is_none(),
                    "tmux restore takes no NAME; it restores every lost session"
                );
                print(&core.session_restore(new)?)?
            }
            SessionCmd::Whoami => print(&core.session_whoami()?)?,
            SessionCmd::Start { name, new } => {
                print(
                    &do_action(
                        &core,
                        &Actor::from_env(&core),
                        Action::SessionStart {
                            target: name,
                            new,
                            immediate: false,
                        },
                    )
                    .into_result()?,
                )?;
                core.layout_auto_all();
            }
            SessionCmd::Remove { name } => {
                print(
                    &do_action(
                        &core,
                        &Actor::from_env(&core),
                        Action::SessionRemove { name },
                    )
                    .into_result()?,
                )?;
                core.layout_auto_all();
            }
            SessionCmd::Close {
                name,
                note,
                outcome,
                force,
            } => {
                anyhow::ensure!(!force, "--force is supported only on Herdr");
                let answer = do_action(
                    &core,
                    &Actor::from_env(&core),
                    Action::SessionEnd {
                        name,
                        note,
                        outcome,
                        run: None,
                    },
                )
                .into_result()?;
                print(&answer)?;
                core.layout_auto_all();
                if let Some(notice) = answer["project_notice"].as_str() {
                    eprintln!("{notice}");
                }
            }
            SessionCmd::Hook { refresh_observe } => {
                // Legacy/out-of-context hooks stay silent. The opt-in handler never
                // treats missing evidence as ready; metadata I/O errors remain visible.
                let mut input = String::new();
                let _ = std::io::Read::read_to_string(
                    &mut std::io::Read::take(std::io::stdin(), 1 << 20),
                    &mut input,
                );
                if refresh_observe {
                    core.session_refresh_hook(&input)?;
                } else {
                    let _ = core.session_hook(&input);
                }
            }
        },
        Cmd::Msg {
            to,
            text,
            wait,
            context,
            thread,
            plain,
            from_line,
        } => {
            let text = input_text(text, 64 * 1024)?;
            let context = context
                .or_else(|| thread.map(|t| pctl::tell::Config::load().thread_context(&t, &to)));
            anyhow::ensure!(
                !to.trim().is_empty() && !text.trim().is_empty(),
                "usage: msg <to> <text> [--wait] [--context KEY] [--plain]"
            );
            if let Some(line) = &from_line {
                anyhow::ensure!(
                    std::env::var_os("SSH_CONNECTION").is_some(),
                    "--from-line is only accepted over ssh"
                );
                anyhow::ensure!(
                    pctl::tell::valid_line(line),
                    "--from-line is not a sender line"
                );
            }
            let out = pctl::tell::run(
                &core,
                &pctl::tell::Request {
                    to,
                    text,
                    wait,
                    context,
                    from_line,
                    herdr: pctl::tell::HerdrRoute::from_env(),
                },
            );
            let code = out.result.exit_code();
            let mut printed = out.json();
            if code != 0 {
                let detail = printed
                    .get("error")
                    .and_then(|e| e.as_str())
                    .map(String::from)
                    .unwrap_or_else(|| out.result.name().replace('_', " "));
                if let Some(hint) = pctl::feedback::note_failure(&core.state, "tell", code, &detail)
                {
                    printed["hint"] = json!(hint);
                }
            }
            match (plain, code) {
                (false, _) => println!("{}", serde_json::to_string_pretty(&printed)?),
                (true, 0) => println!("{}", out.plain()),
                (true, _) => eprintln!("{}", out.plain()),
            }
            if code != 0 {
                std::process::exit(code);
            }
        }
        Cmd::Context { name } => println!("{}", core.session_context(&name)?),
        Cmd::Feedback {
            with_last_error,
            text,
            file,
            list,
            json,
            done,
            note,
        } => {
            if list || done.is_some() {
                pctl::feedback::housekeeping_allowed(&core)?;
            }
            if list {
                let records = pctl::feedback::list(&core.state)?;
                if json {
                    print(&records)?;
                } else {
                    for r in &records {
                        println!(
                            "{}  {}  {}  {}",
                            r["file"].as_str().unwrap_or("?"),
                            r["at"].as_str().unwrap_or("?"),
                            r["by"].as_str().unwrap_or("?"),
                            r["text"]
                                .as_str()
                                .unwrap_or_else(|| r["error"].as_str().unwrap_or(""))
                                .lines()
                                .next()
                                .unwrap_or_default()
                                .chars()
                                .take(80)
                                .collect::<String>(),
                        );
                    }
                }
            } else if let Some(file) = done {
                print(&pctl::feedback::done(&core.state, &file, note.as_deref())?)?;
            } else {
                let text = feedback_text(text, file)?;
                let (mut record, path) =
                    pctl::feedback::write(&core.state, &text, with_last_error)?;
                record["kept"] = json!(path);
                record["notified"] = json!(false);
                if let Some(to) = pctl::feedback::Config::load().to {
                    // One short line: the note itself stays here.
                    let body = format!(
                        "feedback {} from {}: {}",
                        path.file_name().unwrap_or_default().to_string_lossy(),
                        record["by"].as_str().unwrap_or_default(),
                        text.chars().take(200).collect::<String>()
                    );
                    let sent = pctl::tell::run(
                        &core,
                        &pctl::tell::Request {
                            to,
                            text: body,
                            wait: false,
                            context: None,
                            from_line: None,
                            herdr: None,
                        },
                    );
                    record["notified"] = json!(sent.result.exit_code() == 0);
                    if sent.result.exit_code() != 0 {
                        let out = sent.json();
                        record["notify_error"] = out
                            .get("error")
                            .cloned()
                            .unwrap_or_else(|| json!(sent.result.name()));
                    }
                }
                print(&record)?;
                println!("kept: {}", path.display());
            }
        }
        Cmd::View {
            path,
            project,
            look,
            dark,
            remote,
        } => pctl::view::run(
            &core,
            &path,
            mdv::view::ViewOptions {
                project,
                look: look.map(|l| match l.as_str() {
                    "garage" => mdv::Look::Garage,
                    _ => mdv::Look::Portal,
                }),
                dark,
            },
            remote,
        )?,
        Cmd::Place {
            session,
            beside,
            away,
        } => {
            let way = match (beside, away) {
                (true, _) => "beside",
                (_, true) => "away",
                _ => anyhow::bail!("usage: pctl place <session> --beside | --away"),
            };
            let r = core.place_request(&session, way)?;
            core.layout_auto_all();
            let by = r["by"].as_str().unwrap_or_default();
            println!(
                "asked: {session} {way}{}",
                if beside {
                    format!(" {by}")
                } else {
                    String::new()
                }
            );
        }
        Cmd::Show {
            path,
            title,
            note,
            project,
            answer,
            list,
            full,
            all,
            kind,
            done,
            read,
            open,
        } => {
            if let Some(a) = answer {
                let mut text = a[1].clone();
                if text == "-" {
                    use std::io::Read;
                    text.clear();
                    std::io::stdin().take(16001).read_to_string(&mut text)?;
                }
                mdv::threads::answer(&a[0], &text).map_err(anyhow::Error::msg)?;
                print(&json!({"ok": true, "answered": a[0]}))?
            } else if let Some(key) = done {
                let gone: Vec<(String, String)> = serde_json::from_value(
                    do_action(
                        &core,
                        &Actor::from_env(&core),
                        Action::DocDone { key, project },
                    )
                    .into_result()?,
                )?;
                println!(
                    "done: {}",
                    gone.iter()
                        .map(|(id, title)| format!("{id} {title}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            } else if list {
                let mut docs = core.doc_list_with(project.as_deref(), all);
                docs.retain(|d| kind.as_deref().is_none_or(|k| d.kind == k));
                // The address a person opens, the one the app's Enter uses.
                let web = pctl::web::docs::listener().ok();
                let terse = pctl::agent_is_calling() && !full;
                let rows: Vec<_> = docs
                    .iter()
                    .filter_map(|d| {
                        let mut row = serde_json::to_value(d).ok()?;
                        if let Some(url) =
                            web.and_then(|a| pctl::web::docs::url_at(a, "", &d.id).ok())
                        {
                            row["url"] = json!(url);
                        }
                        Some(if terse { terse_doc(row) } else { row })
                    })
                    .collect();
                print(&rows)?
            } else if let Some(id) = read {
                print(
                    &do_action(&core, &Actor::from_env(&core), Action::DocRead { id })
                        .into_result()?,
                )?
            } else {
                let path = path.context(
                    "usage: pctl show <file|folder> | --list | --answer <req-id> <text>",
                )?;
                let doc = core.doc_show(
                    &path,
                    title.as_deref(),
                    note.as_deref(),
                    project.as_deref(),
                    open.as_deref(),
                )?;
                let mut out = serde_json::to_value(&doc)?;
                // How the person's apps will show it, so an agent says only what they do.
                let viewers = core.viewers_of(&doc);
                if !viewers.is_empty() {
                    out["viewers"] = json!(viewers);
                }
                if let Ok(url) = pctl::web::docs::url("", &doc.id) {
                    out["url"] = json!(url);
                }
                print(&out)?;
                // The computer that holds the project opens it now, with no app running too.
                if doc.open.is_some() {
                    let _ = core.layout_auto(&doc.project, None);
                }
            }
        }
        Cmd::Hooks { cmd } => match cmd {
            HooksCmd::Run { event } => {
                let mut input = String::new();
                let _ = std::io::Read::read_to_string(
                    &mut std::io::Read::take(std::io::stdin(), 1 << 20),
                    &mut input,
                );
                let line = pctl::hooks::run(&core, &event, &input);
                if !line.is_empty() {
                    println!("{line}");
                }
            }
            HooksCmd::Install { dry_run, remove } => print(&pctl::hooks::install_by(
                &core,
                &Actor::from_env(&core),
                remove,
                dry_run,
            )?)?,
        },
        Cmd::Skill { cmd } => match cmd {
            SkillCmd::Install { project, reference } => {
                print(&core.install_skill(&project, reference)?)?
            }
        },
        Cmd::Client { cmd } => match cmd {
            ClientCmd::List => print(&core.clients()?)?,
            ClientCmd::Detach { client } => {
                core.detach(&client)?;
                print(&json!({"ok":true,"result":"client detached; agents retained"}))?
            }
        },
        Cmd::Attach { project } => match project {
            Some(p) => core.attach(&core.resolve_project(&p)?)?,
            None => core.open_default()?,
        },
        Cmd::Worktree { cmd } => match cmd {
            WorktreeCmd::List => print(&core.worktree_list()?)?,
            WorktreeCmd::Remove { name } => print(&core.worktree_remove(&name)?)?,
        },
        Cmd::Web {
            command,
            listen,
            token_file,
            allow_shell,
            docs_listen,
        } => match command {
            Some(WebCmd::Devices { revoke, revoke_all }) => print(&pctl::web::manage_devices(
                &core,
                revoke.as_deref(),
                revoke_all,
            )?)?,
            Some(WebCmd::Qr { docs }) => pctl::web::qr::print(&core, docs)?,
            None => {
                pctl::update::IN_BACKGROUND.store(true, std::sync::atomic::Ordering::Relaxed);
                pctl::web::run(
                    &core,
                    listen.as_deref(),
                    token_file.as_deref(),
                    allow_shell,
                    docs_listen.as_deref(),
                )?
            }
        },
        Cmd::Demo => {
            anyhow::ensure!(
                core.registry()?.projects.is_empty(),
                "demo requires a fresh --state directory"
            );
            let exe = std::env::current_exe()?.to_string_lossy().into_owned();
            let mut projects = vec![];
            let mut runs = vec![];
            for (name, labels) in [
                ("Alpha · 구현", ["implementer", "reviewer"]),
                ("Beta · 실험", ["researcher", "tester"]),
            ] {
                let root = core.state.join(format!("workspace-{}", projects.len() + 1));
                std::fs::create_dir_all(&root)?;
                let p = core.register_project(name, &root)?;
                for label in labels {
                    let a = core.register_agent(
                        &p.id,
                        label,
                        &root,
                        vec![exe.clone(), "worker".into(), "--label".into(), label.into()],
                        "synthetic",
                    )?;
                    let start = Action::SessionStart {
                        target: a.id,
                        new: false,
                        immediate: true,
                    };
                    runs.push(do_action(&core, &Actor::from_env(&core), start).into_result()?);
                }
                projects.push(p);
            }
            print(
                &json!({"projects":projects,"runs":runs,"next":"pctl --state <this-state> attach --project <project-id>","scope":"four synthetic workers; no actual model calls"}),
            )?;
        }
        Cmd::Note {
            text,
            kind,
            project,
        } => print(
            &do_action(
                &core,
                &Actor::from_env(&core),
                Action::Note {
                    project,
                    kind,
                    line: text,
                    by: None,
                },
            )
            .into_result()?,
        )?,
        Cmd::Worker { .. } | Cmd::Find { .. } | Cmd::Recall { .. } | Cmd::Keys { .. } => {
            unreachable!()
        }
    }
    Ok(())
}

/// One dispatch table for the Herdr session surface; never constructs a tmux Core.
fn run_herdr(cmd: &Cmd) -> Result<()> {
    use anyhow::{bail, ensure};
    let sessions = pctl::poh::Sessions::from_env()?;
    match cmd {
        Cmd::Hook { event } => print(&sessions.hook(event == "startup")?),
        Cmd::Session { cmd } => match cmd {
            SessionCmd::Add {
                name,
                cwd,
                project,
                conversation,
                worktree,
                base,
                model,
                task,
                read,
                memory,
                start_timeout,
                project_root,
                argv,
            } => {
                ensure!(
                    worktree.is_none()
                        && base.is_none()
                        && model.is_none()
                        && read.is_empty()
                        && memory.is_none(),
                    "Herdr foundation does not support --worktree, --base, --model, --read or --memory; pass harness model options after --"
                );
                let root = pctl::worktree::project_root(cwd);
                print(&sessions.add(pctl::poh::Add {
                    name,
                    cwd,
                    root: &root,
                    project: project.as_deref(),
                    argv,
                    conversation: conversation.as_deref(),
                    brief: task.as_deref(),
                    start_timeout_s: *start_timeout,
                    project_root: project_root.as_deref().map(PathBuf::as_path),
                })?)
            }
            SessionCmd::List {
                full: _,
                all_runtimes: _,
                project,
                name,
                status,
                idle_since,
            } => {
                ensure!(idle_since.is_none(), "Herdr does not expose quiet hours");
                let rows: Vec<_> = sessions
                    .list()?
                    .into_iter()
                    .filter(|row| {
                        project
                            .as_deref()
                            .is_none_or(|p| row["project"].as_str() == Some(p))
                            && name
                                .as_deref()
                                .is_none_or(|n| row["name"].as_str() == Some(n))
                            && status
                                .as_deref()
                                .is_none_or(|s| row["status"].as_str() == Some(s))
                    })
                    .collect();
                print(&rows)
            }
            SessionCmd::Get { name } => print(&sessions.get(name)?),
            SessionCmd::Read { name, lines } => {
                println!("{}", sessions.read(name, lines.unwrap_or(40))?);
                Ok(())
            }
            SessionCmd::Wait {
                name,
                until,
                matched,
                timeout_ms,
            } => {
                ensure!(
                    matched.is_none(),
                    "Herdr wait observes lifecycle state; --match is unsupported"
                );
                print(&sessions.wait(name, until, *timeout_ms)?)
            }
            SessionCmd::Close {
                name,
                outcome,
                note,
                force,
            } => {
                let outcome = outcome
                    .as_deref()
                    .context("Herdr close requires --outcome")?;
                let outcome = serde_json::from_value(json!(outcome))
                    .context("outcome must be accepted, reworked, escalated or abandoned")?;
                print(&sessions.close(name, outcome, note.clone(), *force)?)
            }
            SessionCmd::Whoami => print(&sessions.whoami()?),
            SessionCmd::Restore {
                name,
                all,
                new,
                keep_leftovers,
            } => {
                ensure!(!new, "Herdr restore always resumes; --new is unsupported");
                ensure!(name.is_some() || *all, "name a session or pass --all");
                let outcome = sessions.restore(name.as_slice(), *keep_leftovers)?;
                for row in &outcome.rows {
                    println!("{row}");
                }
                leftover_line(&outcome.rows);
                if outcome.failed {
                    std::process::exit(1);
                }
                Ok(())
            }
            SessionCmd::Restart { name, force, new } => {
                ensure!(
                    !force && !new,
                    "Herdr restart resumes an idle or resting session; --force and --new are unsupported"
                );
                let row = sessions.restart(name)?;
                println!("{row}");
                leftover_line(std::slice::from_ref(&row));
                if matches!(
                    row["result"].as_str(),
                    Some(
                        "refused"
                            | "error"
                            | "closed"
                            | "conversation_mismatch"
                            | "argv_mismatch"
                            | "duplicate"
                            | "interrupted"
                    )
                ) {
                    std::process::exit(1);
                }
                Ok(())
            }
            _ => bail!(
                "this session verb is not implemented on Herdr; use the native Herdr operation"
            ),
        },
        _ => bail!("unsupported Herdr command"),
    }
}

/// Lines for a person after a Herdr restore: each old pane left in place, with the command that
/// closes it. PCTL never closes one itself (Herdr cannot stop input to a pane).
fn leftover_line(rows: &[serde_json::Value]) {
    for row in rows {
        for kept in row["leftovers"].as_array().into_iter().flatten() {
            let pane = kept["pane"].as_str().unwrap_or("?");
            eprintln!(
                "{}: old pane {pane} left in place ({}); when nothing of yours runs or is typed there, close it: {}",
                row["name"].as_str().unwrap_or("?"),
                kept["kept"].as_str().unwrap_or("kept"),
                kept["close"]
                    .as_str()
                    .map_or_else(|| format!("herdr pane close {pane}"), str::to_owned),
            );
        }
    }
}
