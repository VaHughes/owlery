#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# The queue panel while something is actually moving, and after it stops.
#
# Everything the panel *says* is decided in `queue_view` and unit-tested there:
# the speed, the time left, the sentence a finished run gets. What no test
# without a display can settle is whether those strings reach the screen at all
# — the throughput label is a widget packed into the panel head, and the run
# report is a widget in the footer, and a label that was never appended looks
# exactly like a label with nothing to say.
#
# It needs a transfer that lasts long enough to have a speed. The rig is on
# loopback, where the 2.4 MB `app.js` is gone in under the meter's 750 ms
# minimum span, so this makes a large sparse file and pulls that instead:
# sparse costs nothing on disk and every byte of it still crosses the wire,
# because OpenSSH does not compress unless asked.
#
# Prints where the screenshots landed; a human reads them.
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
# shellcheck source=preflight.sh
. "$HERE/preflight.sh"
uitest_preflight "$REPO" || exit 1
uitest_fresh_build "$REPO" || exit 1
WORK=${OWLERY_UITEST_WORK:-/tmp/owlery-uitest}
RUN=$WORK/run; rm -rf "$RUN"; mkdir -p "$RUN/state" "$WORK/shots"
# `rm -rf "$UP"` and remake it, not `"$UP"/*`: the glob does not match
# dotfiles, so a `.git` left by another script survived every "clean" and
# then shifted every row index in this one. It took a pane full of rows
# nobody put there to notice.
UP=$REPO/spike/rig/sandbox/releases/uploads; rm -rf "${UP:?}"; mkdir -p "$UP"
# Big enough to still be going several seconds later, which is what gives the
# meter a window to measure over and the ETA something to count down.
BIG=${OWLERY_UITEST_BIG:-512M}
truncate -s "$BIG" "$UP/payload.bin"
DLOG=$WORK/daemon.log; ALOG=$WORK/app.log; rm -f "$DLOG" "$ALOG"

geo() { hyprctl clients -j | python3 -c "
import json,sys
for c in json.load(sys.stdin):
    if c['class']=='io.owlery.Owlery':
        print(f\"{c['at'][0]},{c['at'][1]} {c['size'][0]}x{c['size'][1]}\"); break
"; }
settle() { local last="" n=0; for _ in $(seq 1 400); do g=$(geo); [ -z "$g" ] && continue
  if [ "$g" = "$last" ]; then n=$((n+1)); else n=0; last=$g; fi; [ $n -ge 25 ] && break; done; }
pause() { for _ in $(seq 1 ${1:-200}); do hyprctl clients -j >/dev/null 2>&1; done; }

HOME=$RUN XDG_STATE_HOME=$RUN/state XDG_CONFIG_HOME=$RUN/.config \
  OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config \
  "$REPO/target/debug/owlery-daemon" > "$DLOG" 2>&1 &
DPID=$!
for _ in $(seq 1 300); do grep -q "listening on" "$DLOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
HOME=$RUN XDG_CONFIG_HOME=$RUN/.config OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config RUST_LOG=owlery=info \
  "$REPO/target/debug/owlery" spike-direct "$UP" > "$ALOG" 2>&1 &
APID=$!
for _ in $(seq 1 400); do grep -q "host key checked" "$ALOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
settle; wtype -k space
for _ in $(seq 1 600); do grep -q "connected" "$ALOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
pause 400; settle

ACTIVE=$(hyprctl activewindow -j | python3 -c "import json,sys;print(json.load(sys.stdin).get('class',''))")
[ "$ACTIVE" = "io.owlery.Owlery" ] || { echo "ABORT: focus is on '$ACTIVE'"; kill $APID $DPID; exit 1; }

grim -g "$(geo)" "$WORK/shots/q0-idle.png"; echo "0. panel with nothing queued"

# Tab twice: the cycle is local pane, remote pane, queue. The payload is on the
# server, so this is a download — and a download is the direction whose speed
# the daemon measures from bytes it is writing itself.
wtype -k Tab; pause 100
wtype -k Tab; pause 100
wtype -k Down; pause 120
wtype -k F5
pause 300; settle
grim -g "$(geo)" "$WORK/shots/q1-running.png"; echo "1. mid-transfer — speed and time left"
pause 900; settle
grim -g "$(geo)" "$WORK/shots/q2-running.png"; echo "2. later in the same transfer"

# Wait for the queue to go quiet, which is the moment the report is written.
for _ in $(seq 1 4000); do grep -q "finished" "$DLOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
pause 600; settle
grim -g "$(geo)" "$WORK/shots/q3-finished.png"; echo "3. after it lands — the run report"

# And the half that matters more: a run that did not go cleanly. Enqueued
# straight at the daemon rather than through the window, because there is no
# gesture for "transfer this from a host that does not exist" — and a failure
# that reaches the panel over the bus is the same failure a real one would be.
#
# It takes about half a minute: the engine tries five times with a growing
# backoff, and the point of the report is that it says nothing until the daemon
# has actually given up.
busctl --user call io.owlery.Daemon /io/owlery/Daemon io.owlery.Queue1 \
  Enqueue ssss download nosuchhost.invalid "$RUN/never.bin" /srv/never.bin >/dev/null 2>&1 \
  || echo "  (could not enqueue the failing job — skipping the failure shots)"
pause 900; settle
grim -g "$(geo)" "$WORK/shots/q4-retrying.png"; echo "4. failing, but coming back — 'trying again'"

for _ in $(seq 1 20000); do grep -q "giving up" "$DLOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
pause 900; settle
grim -g "$(geo)" "$WORK/shots/q5-gave-up.png"; echo "5. given up — the run report names it"

echo
echo "shots in $WORK/shots"
echo "  q1/q2  a rate on the running row and in the panel head, and a time left"
echo "  q3     the run report in the footer"
echo "  q4     a failed row the daemon is still coming back to"
echo "  q5     the report once it is really over"
kill $APID $DPID 2>/dev/null; wait 2>/dev/null
rm -f "$UP/payload.bin"
