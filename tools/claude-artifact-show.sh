#!/usr/bin/env bash
# Claude Code PostToolUse hook for the `Artifact` tool: a page or document the agent just published
# from a local .html/.md file is also shown in PCTL, beside the agent's cell (`pctl show --open beside`).
# Reads the hook JSON on stdin. Does nothing outside a PCTL session ($PCTL_AGENT_ID unset), for an
# asset upload, when the call has no local file, or for a session that is not its project's main
# (a worker sends the link to its main, which decides what the person reads). Always exits 0, so it
# never blocks the tool.
# $PCTL_BIN names the pctl binary (default: pctl).
trap 'exit 0' ERR
[ -n "${PCTL_AGENT_ID:-}" ] || exit 0
command -v jq >/dev/null 2>&1 || exit 0
in=$(cat)
file=$(jq -r '.tool_input.file_path // empty' <<<"$in" 2>/dev/null) || exit 0
[ -n "$file" ] || exit 0
[ "$(jq -r '.tool_input.asset // false' <<<"$in")" = true ] && exit 0
case $(jq -r '.tool_input.action // "publish"' <<<"$in") in publish) ;; *) exit 0 ;; esac
case $file in *.html | *.md) ;; *) exit 0 ;; esac
case $file in /*) ;; *) file=$(jq -r '.cwd // empty' <<<"$in")/$file ;; esac
[ -f "$file" ] || exit 0
title=$(jq -r '.tool_input.title // empty' <<<"$in")
if [ -z "$title" ]; then
  case $file in
    *.html) title=$(sed -n 's:.*<title>\(.*\)</title>.*:\1:p' "$file" | head -n 1) ;;
    *) title=$(sed -n 's:^# *::p' "$file" | head -n 1) ;;
  esac
fi
[ -n "$title" ] || title=$(basename "$file")
pctl=${PCTL_BIN:-pctl}
me=$("$pctl" session whoami 2>/dev/null | jq -r '.name // empty')
[ -n "$me" ] || exit 0
[ "$("$pctl" session get "$me" 2>/dev/null | jq -r '.project_main')" = true ] || exit 0
"$pctl" show "$file" --open beside --title "$title" >/dev/null 2>&1
exit 0
