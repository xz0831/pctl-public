#!/bin/sh
# pctl-herdr-shell 2
# The stable entry point only execs the installed compiled supervisor. It never resolves argv.
unset PCTL_TELL_RECEIPT PCTL_TELL_SENDER_HOST
runner=@RUNNER@
pctl=@PCTL@
shell=${PCTL_HERDR_SHELL:-@SHELL@}
case $shell in /*) ;; *) shell=/bin/sh ;; esac
[ -x "$shell" ] && [ ! -d "$shell" ] || shell=/bin/sh
if [ -x "$runner" ]; then
  exec "$runner" herdr launch-shell "$pctl" "$shell" "$@"
fi
unset PCTL_LAUNCH
exec "$shell" "$@"
