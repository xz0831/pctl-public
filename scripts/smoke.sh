#!/usr/bin/env bash
# Offline smoke test: real tmux, two fake agents, no model, no network.
# Covers session create/list/read/input/attach, name-addressed send/reply with
# delivery evidence, duplicate and blocked refusals, and restart. Leaves nothing running.
# Usage: scripts/smoke.sh [path/to/pctl]   (tmux: $PCTL_TMUX, else tmux on PATH;
#        work folder: $PCTL_SMOKE_DIR, default /tmp)
set -u
B=${1:-$(command -v pctl)} || { echo "FAIL pctl not found"; exit 1; }
B=$(cd "$(dirname "$B")" && pwd)/$(basename "$B")
T=${PCTL_TMUX:-$(command -v tmux)} || { echo "FAIL tmux not found"; exit 1; }
base=${PCTL_SMOKE_DIR:-/tmp}
for v in $(compgen -e); do case $v in PCTL_* | TMUX | TMUX_PANE) unset "$v" ;; esac; done
root=$(mktemp -d "$base/pctl-smoke.XXXXXX") || { echo "FAIL cannot create a folder in $base"; exit 1; }
export XDG_CONFIG_HOME=$root/config  # no [server] start_env from the person's config
S=$root/s
n=0
cleanup() {
  "$T" -S "$root/outer.sock" kill-server 2>/dev/null
  "$T" -S "$S/tmux.sock" kill-server 2>/dev/null
}
trap cleanup EXIT
p() { "$B" --state "$S" --tmux "$T" "$@"; }
pass() { n=$((n + 1)); echo "PASS $n $1"; }
fail() { echo "FAIL $1"; echo "kept for inspection: $root"; exit 1; }
waitfor() { for _ in $(seq 1 100); do eval "$1" && return 0; sleep 0.1; done; return 1; }
field() { p session get "$1" | sed -n "s/.*\"$2\":[[:space:]]*\"\([^\"]*\)\".*/\1/p"; } # scalar identifier field
as() { # Run tell beneath the session, where its sender context belongs.
  local who=$1; shift
  local request pane i
  request=$(mktemp -d "$root/caller.XXXXXX") || return 1
  {
    printf '#!/bin/bash\n'
    printf '%q ' "$B" --state "$S" --tmux "$T" msg "$@"
    printf '> %q 2> %q\n' "$request/out" "$request/err"
    printf 'rc=$?\nprintf "%%s\\n" "$rc" > %q\nmv %q %q\n' "$request/status.new" "$request/status.new" "$request/status"
  } > "$request/call.sh"
  pane=$(field "$who" pane)
  "$T" -S "$S/tmux.sock" send-keys -t "$pane" -l "__pctl_test_call__ $request/call.sh"
  "$T" -S "$S/tmux.sock" send-keys -t "$pane" Enter
  for i in $(seq 1 600); do
    if [ -s "$request/status" ]; then
      cat "$request/out"; cat "$request/err" >&2
      return "$(cat "$request/status")"
    fi
    sleep 0.1
  done
  echo "caller probe timed out: $who" >&2; return 1
}

echo "pctl $("$B" --version) | $("$T" -V) | $(uname -sm) | state $S"
cat >"$root/agent" <<'EOF'
#!/bin/sh
# Fake agent: echoes each line; "block" shows an approval prompt; "clear" redraws an idle prompt.
echo "> "
while IFS= read -r line; do
  case "$line" in
    __pctl_test_call__\ *) printf '\033[2J\033[H> \n'; /bin/bash "${line#__pctl_test_call__ }"; echo "> " ;;
    block*) echo "Do you want to proceed?"; echo "❯ 1. Yes" ;;
    clear*) printf '\033[2J\033[H> \n' ;;
    *) echo "got: $line"; echo "> " ;;
  esac
done
EOF
mkdir -p "$root/alpha" "$root/beta"

out=$(p session add --name alpha --cwd "$root/alpha" --project smoke -- /bin/sh "$root/agent" 2>&1) ||
  fail "first start without PCTL_STANDALONE=1: $out"
[ "$(field alpha process)" = running ] && [ "$(p session list | grep -o '"name":' | wc -l | tr -d ' ')" = 1 ] ||
  fail "first start must register one running session: $out"
pass "first start without PCTL_STANDALONE=1 starts a server and registers one session"
export PCTL_STANDALONE=1

p session add --name beta --cwd "$root/beta" --project smoke -- /bin/sh "$root/agent" >/dev/null || fail "session add beta"
[ "$(field alpha process)" = running ] && [ "$(field beta process)" = running ] || fail "sessions not running"
pass "session add creates and starts two agent panes"
list=$(p session list)
grep -q '"name":[[:space:]]*"alpha"' <<<"$list" && grep -q '"name":[[:space:]]*"beta"' <<<"$list" || fail "session list: $list"
pass "session list shows both"
p session add --name alpha --cwd "$root/alpha" --project smoke -- /bin/sh "$root/agent" 2>&1 | grep -q conflict ||
  fail "duplicate name accepted"
pass "duplicate session name is refused"

waitfor '[ "$(field alpha status)" = idle ]' || fail "alpha never idle: $(field alpha status)"
p session prompt alpha "hello smoke" >/dev/null || fail "prompt"
waitfor 'p session read alpha --lines 5 | grep -q "got: hello smoke"' || fail "prompt not echoed"
pass "session prompt types a line; session read shows the answer"

pid=$(p project list | sed -n 's/.*"id":[[:space:]]*"\([^"]*\)".*/\1/p' | head -1)
"$T" -S "$root/outer.sock" new-session -d -x 120 -y 40 \
  "env -u TMUX PCTL_STANDALONE=1 '$B' --state '$S' --tmux '$T' attach --project $pid"
waitfor '[ -n "$("$T" -S "$S/tmux.sock" list-clients 2>/dev/null)" ]' || fail "attach: no client"
active=$("$T" -S "$S/tmux.sock" list-clients -F '#{pane_id}')
[ "$active" = "$(field alpha pane)" ] || [ "$active" = "$(field beta pane)" ] || fail "attach landed on an unregistered pane: $active"
[ "$("$T" -S "$S/tmux.sock" list-panes -a -F '#{pane_id}' | wc -l | tr -d ' ')" = 2 ] || fail "unexpected control-panel/placeholder pane"
"$T" -S "$root/outer.sock" send-keys -t 0 'raw-smoke' Enter
waitfor 'p session read alpha --lines 10 | grep -q "got: raw-smoke" || p session read beta --lines 10 | grep -q "got: raw-smoke"' || fail "raw attach typing"
"$T" -S "$root/outer.sock" kill-server
pass "attach lands on an agent pane; raw typing reaches it; no manager exists"
"$T" -S "$root/outer.sock" new-session -d -x 120 -y 40 \
  "env -u TMUX -u NO_COLOR '$B' --state '$S' --tmux '$T'; echo APP-LEFT; sleep 60"
waitfor '"$T" -S "$root/outer.sock" capture-pane -p -t 0 | grep -qF "▾ "' || fail "app did not open"
"$T" -S "$root/outer.sock" send-keys -t 0 C-b q
waitfor '"$T" -S "$root/outer.sock" capture-pane -p -t 0 | grep -q APP-LEFT' || fail "app Leave"
[ "$(field alpha process)" = running ] && [ "$(field beta process)" = running ] || fail "Leave stopped an agent"
"$T" -S "$root/outer.sock" kill-server
pass "pctl alone opens the app; Leave exits and both agents survive"

sent=$(as alpha beta "please review" 2>&1)
grep -q '"result"' <<<"$sent" || fail "tell: $sent"
waitfor 'p session read beta --lines 20 | grep -q "please review"' || fail "message not visible to recipient"
pass "tell delivers a message by session name"
rep=$(as beta alpha "approved" 2>&1)
grep -q '"result"' <<<"$rep" || fail "reply: $rep"
waitfor 'p session read alpha --lines 20 | grep -q "approved"' || fail "reply not visible to sender"
pass "tell returns a reply to the sender"

p session prompt beta "block" >/dev/null
waitfor '[ "$(field beta status)" = blocked ]' || fail "blocked not detected: $(field beta status)"
p session prompt beta "yes" 2>&1 | grep -q blocked || fail "prompt into a blocked session was accepted"
p session restart beta --force 2>&1 | grep -q blocked || fail "restart of a blocked session was accepted"
pass "a session waiting for a human decision is reported and never typed into or restarted"

old=$(field alpha run_id)
p session restart alpha >/dev/null 2>&1 || p session restart alpha --new >/dev/null || fail "restart"
waitfor '[ "$(field alpha process)" = running ] && [ "$(field alpha run_id)" != "$old" ]' || fail "restart run"
[ "$(p session list | grep -o '"name":' | wc -l | tr -d ' ')" = 2 ] || fail "restart duplicated a session"
pass "restart replaces the run under the same name"

echo "OK $n checks"
