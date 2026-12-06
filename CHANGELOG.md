# Changelog

## 0.12.10

- Append sender host, receiver host, direction, and a shared receipt ID to `tell.log` without changing its first five columns or logging message text. Preserve provenance through queue events and notices. Accept older peers in both directions through SSH environment metadata and empty legacy receipts. Preserve unknown old queue origins, mark relays explicitly, group failed-delivery rows by receipt, and clear request metadata from child environments.
- Preserve the inline positive-empty cleanup receipt while native input and delivery run in the background.
- Keep a first start packet queued while Claude waits for folder trust, including trust answered after the startup grace period.
- Wait for positive paste readback during a fresh Claude conversation's startup. Confirm its first submission against the native user record when the transcript store is available, so a transient empty redraw cannot report delivery.
- Return status reads promptly while one locked delivery helper handles the held message, with a 125-second process-group deadline, hold backoff, and a caller binary identity check.
- Poll an empty composer's first native receipt until its deadline. Deliver folded first briefs through retained paste ownership; leave unproven badges untouched. End unresolved native-name waits and permit later renames.
- Normalize prompt line endings before paste; restart web listeners in place after a binary replacement and expose helper refusal reasons.
- Recognize Claude's unnumbered trust choices as a dialog and report pre-paste transcript errors as `not_sent`.

### Known issues

- The 0.12.9 baseline also fails the harness update visibility check and five browser checks: phone terminal Back navigation, Firefox reader text offset, unified browser style lookup in Chromium and Firefox, and the wide-browser unified check. These remain unresolved in this release.
- `LIVE-SERIAL-1`: overlapping live-page input requests can serialize behind the shared lock and expire. Scheduled for 0.12.11.
- `RESTART-CHURN-1`: restarting an idle app can be refused as `pane_work_unknown` when short-lived helper children change during inspection. Scheduled for 0.12.11.

When installing this version, a running `pctl web` restarts itself into the replacement binary while retaining its listening addresses and configuration. Notify the operators of the shared listener before installation.
