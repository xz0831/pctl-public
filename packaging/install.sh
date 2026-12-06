#!/bin/sh
# Offline install: check the files, then copy bin/pctl into a bin directory. No network, no root.
# Usage: sh install.sh [bin-dir]   (default: $HOME/.local/bin)
# Before replacing an installed pctl that has `pctl upgrade check`, it asks which live runners and
# long-lived pctl processes still run an older binary and stops while any does. Override, for a
# person and an agent alike: PCTL_INSTALL_FORCE=1 sh install.sh ... ; every refusal and override is
# a line in ${PCTL_STATE:-$HOME/.local/state/pctl}/install.log.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
dest=${1:-$HOME/.local/bin}
if command -v sha256sum >/dev/null; then sum="sha256sum"; else sum="shasum -a 256"; fi
(cd "$here" && $sum -c SHA256SUMS >/dev/null) || { echo "install: checksum mismatch; download the ZIP again" >&2; exit 1; }
install_log=${PCTL_STATE:-$HOME/.local/state/pctl}/install.log
install_who=person:$(id -un 2>/dev/null || echo unknown)
[ -z "${PCTL_AGENT_ID:-}" ] || install_who=agent:$PCTL_AGENT_ID
install_note() {
  install_dir=$(dirname "$install_log")
  mkdir -p "$install_dir" && chmod 700 "$install_dir" &&
    printf '%s %s %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$install_who" "$*" >>"$install_log"
}
if [ -x "$dest/pctl" ] && "$dest/pctl" upgrade --help >/dev/null 2>&1; then
  # Exit 0: nothing older is running. 1: something older (or unreadable) is. 3: no process list.
  check=0
  report=$("$dest/pctl" upgrade check 2>&1) || check=$?
  if [ "$check" != 0 ]; then
    echo "install: not replacing $dest/pctl: processes still run an older pctl (or could not be listed; exit $check):" >&2
    [ -z "$report" ] || printf '%s\n' "$report" >&2
    if [ "${PCTL_INSTALL_FORCE:-}" = 1 ]; then
      # An override that cannot be recorded is not made.
      if ! install_note "install forced over running older processes (exit $check): $(printf '%s' "$report" | tr '\n' ';')"; then
        echo "install: PCTL_INSTALL_FORCE=1, but $install_log cannot be written; not replacing (fix that path, or replace by hand)" >&2
        exit 1
      fi
      echo "install: PCTL_INSTALL_FORCE=1: replacing anyway (recorded in $install_log)" >&2
    else
      install_note "install refused (check exit $check): $(printf '%s' "$report" | tr '\n' ';')" ||
        echo "install: warning: could not record this refusal in $install_log" >&2
      echo "install: wait for the WAIT lines above to end and run this again, or set PCTL_INSTALL_FORCE=1 to replace anyway" >&2
      exit 1
    fi
  fi
fi
mkdir -p "$dest"
cp "$here/bin/pctl" "$dest/pctl.new" && chmod 755 "$dest/pctl.new" && mv -f "$dest/pctl.new" "$dest/pctl"
echo "installed: $dest/pctl ($("$dest/pctl" --version))"
# `msg`, the agents' message command, is pctl under that name; another program named msg stays.
if [ ! -e "$dest/msg" ] || [ "$(readlink "$dest/msg" || true)" = pctl ]; then
  ln -sfn pctl "$dest/msg" && echo "installed: $dest/msg (agent messages; --plain for a readable line)"
else
  echo "note: $dest/msg is another program; msg not linked" >&2
fi
# Update only exact stock content or a guide whose bytes still match our last installed hash.
skill() {
  f=$1/pctl/SKILL.md
  stamp=$1/pctl/.pctl-managed.sha256
  case $1 in /*) ;; *) echo "note: skill path must be absolute: $1; use $here/SKILL.md manually" >&2; return ;; esac
  dir=$1/pctl
  while [ "$dir" != / ]; do
    if [ -L "$dir" ] || { [ -e "$dir" ] && [ ! -d "$dir" ]; }; then
      echo "note: $f is another skill; kept (linked or non-directory parent; review $here/SKILL.md manually)" >&2
      return
    fi
    dir=$(dirname "$dir")
  done
  if [ -L "$f" ] || [ -L "$stamp" ] || { [ -e "$f" ] && [ ! -f "$f" ]; } || { [ -e "$stamp" ] && [ ! -f "$stamp" ]; }; then
    echo "note: $f is another skill; kept (linked or non-file guide/ownership record; review $here/SKILL.md manually)" >&2
    return
  fi
  if [ -f "$f" ] && ! cmp -s "$here/SKILL.md" "$f"; then
    hash=$($sum "$f" | awk '{print $1}')
    saved=$(cat "$stamp" 2>/dev/null || true)
    # Exact unmodified guide shipped before ownership records (v0.12.5).
    if [ "$hash" != "$saved" ] && [ "$hash" != 64bf8d0af2b77e012bd51778dfa520a3c4a5a27a2806a71715eea7320f17d6ea ]; then
      echo "note: $f is another skill; kept (customized; compare with $here/SKILL.md manually)" >&2
      return
    fi
  fi
  mkdir -p "$1/pctl"
  if cmp -s "$here/SKILL.md" "$f"; then
    echo "skill: $f (already installed) for $2"
  else
    cp "$here/SKILL.md" "$f"
    echo "installed: $f (the pctl skill) for $2"
  fi
  $sum "$f" | awk '{print $1}' >"$stamp"
}
# Keep existing copies current without introducing a higher-priority guide over customization.
existing_skills() {
  skill_label=$1 skill_default=$2 skill_found=0
  shift 2
  for skill_root in "$@"; do
    if [ -e "$skill_root/pctl" ] || [ -L "$skill_root/pctl" ]; then
      skill "$skill_root" "$skill_label"
      skill_found=1
    fi
  done
  if [ "$skill_found" = 0 ]; then skill "$skill_default" "$skill_label"; fi
}
first_root() {
  for candidate in "$@"; do
    if [ -e "$candidate" ] || [ -L "$candidate" ]; then printf '%s\n' "$candidate"; return; fi
  done
}
kimi_root=
if command -v kimi >/dev/null; then
  # Select before other CLIs create roots: Kimi can use first-match brand discovery.
  kimi_root=$(first_root "$HOME/.kimi/skills" "$HOME/.claude/skills" "$HOME/.codex/skills" "$HOME/.config/agents/skills" "$HOME/.agents/skills")
  kimi_root=${kimi_root:-$HOME/.kimi/skills}
  existing_skills "Kimi Code CLI" "$kimi_root" "$HOME/.kimi/skills" "$HOME/.claude/skills" "$HOME/.codex/skills" "$HOME/.config/agents/skills" "$HOME/.agents/skills"
fi
if command -v opencode >/dev/null; then
  opencode_root=${OPENCODE_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/opencode}/skills
  existing_skills OpenCode "$opencode_root" "$opencode_root" "$HOME/.claude/skills" "$HOME/.agents/skills"
fi
if command -v claude >/dev/null; then
  skill "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/skills" "Claude Code"
fi
if command -v codex >/dev/null; then
  skill "${CODEX_HOME:-$HOME/.codex}/skills" Codex
fi
if [ -n "$kimi_root" ]; then
  kimi_after=$(first_root "$HOME/.kimi/skills" "$HOME/.claude/skills" "$HOME/.codex/skills" "$HOME/.config/agents/skills" "$HOME/.agents/skills")
  if [ "$kimi_after" != "$kimi_root" ]; then
    echo "note: Kimi first-match conflict: $kimi_after now precedes $kimi_root after another CLI's install; compare/reconcile their skills or review merge_all_available_skills manually" >&2
  fi
  if [ ! -f "$kimi_after/pctl/SKILL.md" ]; then
    for candidate in "$HOME/.kimi/skills" "$HOME/.claude/skills" "$HOME/.codex/skills"; do
      if [ -f "$candidate/pctl/SKILL.md" ]; then
        echo "note: Kimi first-match conflict: $candidate/pctl/SKILL.md stays below $kimi_after; compare/reconcile the guide there or review merge_all_available_skills manually" >&2
        break
      fi
    done
  fi
fi
echo "agents: check pctl is listed in the harness's skills; run /pctl or invoke its skill explicitly to verify."
echo "custom launchers/skill directories: run this installer with the same home variables, or load $here/SKILL.md explicitly."
echo 'agents without skills: add to their project instructions: Read the packaged PCTL SKILL.md for msg, pctl show <file> --open beside, session readback and reporting; pctl help show for visual choices.'
t=${PCTL_TMUX:-$(command -v tmux || true)}
if [ -z "$t" ]; then
  echo "warning: tmux not found; install tmux 3.8 or newer, or set PCTL_TMUX" >&2
else
  v=$("$t" -V | sed 's/^tmux //; s/^next-//')
  case $v in [0-2].* | 3.[0-7] | 3.[0-7][a-z]) echo "warning: $t is tmux $v; pctl needs 3.8 or newer" >&2 ;; esac
fi
case :$PATH: in *:"$dest":*) ;; *) echo "note: add $dest to PATH" ;; esac
echo "next: export PCTL_STANDALONE=1   (see pctl.env.example), then: bash $here/smoke.sh $dest/pctl"
