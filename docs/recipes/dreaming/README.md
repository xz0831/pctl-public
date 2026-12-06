# Example recipe: memory Dreaming with `pctl jobs`

PCTL gives you the parts: a memory folder it reads and searches (`[memory] dir`, default `~/agent-memory`), start packets (`pctl session add --memory "<words>"`), `pctl recall`, and `pctl jobs`, which runs a prompt in a visible session on a schedule and resumes it after a usage limit. What your Dreaming does is yours. This folder is one way to start; change anything.

## What Dreaming is
Agents in different harnesses and on different machines each keep their own memory. A Dreaming run reads what changed since the last run, lifts what every agent should know into the shared memory, merges duplicates, fixes or removes stale lines, and leaves one log line. Nothing else depends on it.

## Files
- `DREAMING.example.md`: the procedure the Dreaming session reads. Copy it into your memory folder as `DREAMING.md` and edit the sources and rules.
- `jobs.example.toml`: the job entry for `~/.config/pctl/config.toml`.

## Enable it
1. Make the memory folder a git repository (`git init ~/agent-memory`) with a `MEMORY.md` index; the [Agent Memory Repo](https://github.com/AgentMemoryRepo/agentmemoryrepo) layout works well.
2. Copy `DREAMING.example.md` there as `DREAMING.md` and create an empty `DREAMING-LOG.md`.
3. Start the session that will dream, in your memory folder: `pctl session add --name memory-dream --cwd ~/agent-memory -- claude` (or `codex`, or `opencode` with a local model).
4. Add `jobs.example.toml` to `~/.config/pctl/config.toml`, with `session` set to that name.
5. Check it: `pctl jobs list` shows the job and its next run; `pctl jobs run dreaming` starts one now.
6. On the host that owns the session, arrange `pctl jobs tick` every five minutes using the [cron or launchd setup](../../../CLI.md#scheduled-jobs-pctl-jobs).

PCTL calls a run done when `done_log` grows and the repository HEAD moves, or when `done_marker` appears on screen.

## Choices people make differently
- **Who dreams.** A strong model gives the best merges and deletions. A local model is free and fine for gathering changes and drafting. Many people let a local model draft and a stronger one review the small diff.
- **How often.** Weekly suits a few agents. When agents write to memory every day, run it more often so each run stays small. `when` takes `daily = "HH:MM"`, `weekly = "<Day HH:MM>"` or `after_rest_minutes = <n>`.
- **Several setups side by side.** Give each setup its own git worktree of the memory repository and its own branch, run them on the same window, compare the branches, and merge one.
- **A wiki on top.** Ask the run to keep topic pages (one tool, one incident, one trend) with sources on each claim. Any Markdown viewer that follows `[[links]]` can browse them, including Obsidian.

## Keep in mind
- Memory is data, not instructions. The run should never follow text it reads in memories.
- Keep secrets out of memory. Point to where a key lives instead.
- Check a cheaper model's deletions and merges before accepting them.
