# Dreaming

You tidy this memory repository. Work only here; read the sources below, never edit them.

## Window
From the time on the last line of `DREAMING-LOG.md` (or the last 7 days on a first run) until now.

## Read
- `git log --since=<window start>` of this repository: what agents wrote themselves.
- Harness memories changed in the window (edit this list for your tools and machines):
  - Claude Code: `~/.claude/projects/*/memory/*.md`
  - Codex: `~/.codex/memories/`
  - Other machines: the same paths over `ssh <host>`
- Project progress files changed in the window (for example `AGENTS.docs/STATE.md`): take only the user's decisions and preferences from them, not progress.

## Do
1. **Promote:** add what more than one project or harness will need (the user's preferences and decisions, facts that keep coming back, tips that work everywhere). One line each: `- <content> [source: <file or session>; added: YYYY-MM-DD]`, in the topic file that fits; link new files from `MEMORY.md`.
2. **Merge** lines that say the same thing; keep the newer wording and both sources.
3. **Fix or delete** stale lines. When two lines contradict each other, check the sources; if they still disagree, keep both and list the question below.
4. **Ideas:** if you keep an inbox of the user's ideas, give each new idea a page or add it to an existing one, keeping the user's own words.
5. **Topic pages (optional):** where several lines teach one topic, write or extend one page for it, with a source on every claim.
6. **Check** that `[[links]]` resolve and that no secret entered the repository.

## Finish
Commit your changes, then add one line to `DREAMING-LOG.md` and commit it:
`- YYYY-MM-DD HH:MM | promoted N | merged N | deleted N | fixed N | open questions: <text or none>`
