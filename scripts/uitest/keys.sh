#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Opening a directory with Enter must leave the keyboard in the pane.
#
# When a pane redraws it destroys the row that had focus, and GTK hands focus to
# the next focusable thing — which is the pane header's "back to the connect
# sheet" button. So a second Enter, the most ordinary key in a file browser,
# dropped the session. This is the regression test for that.
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
# shellcheck source=preflight.sh
. "$HERE/preflight.sh"
uitest_preflight "$REPO" || exit 1
uitest_fresh_build "$REPO" || exit 1
WORK=${OWLERY_UITEST_WORK:-/tmp/owlery-uitest}
RUN=$WORK/run; rm -rf "$RUN"; mkdir -p "$RUN/state" "$RUN/deep/deeper" "$WORK/shots"
printf 'x\n' > "$RUN/deep/inside.txt"
# `rm -rf "$UP"` and remake it, not `"$UP"/*`: the glob does not match
# dotfiles, so a `.git` left by another script survived every "clean" and
# then shifted every row index in this one. It took a pane full of rows
# nobody put there to notice.
UP=$REPO/spike/rig/sandbox/releases/uploads; rm -rf "${UP:?}"; mkdir -p "$UP"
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

wtype -k Tab; pause 100            # into the local pane
# Filter to the directory, then open it. Filtering first matters: it is the
# sequence that broke, because the filter is cleared by the navigation and any
# rule that decides focus from the *new* filter therefore decides "no".
wtype "deep"; pause 200
wtype -k Return; pause 500; settle
wtype -k Return; pause 500; settle # this is the press that used to leave
grim -g "$(geo)" "$WORK/shots/k1-after-two-enters.png"

echo "== did two Enters drop the session?"
if ! grep -Fq "pane listed side=Local path=$RUN/deep refresh=false" "$ALOG" ||
   [ "$(grep -Fc "pane listed side=Local path=$RUN refresh=false" "$ALOG")" -lt 2 ]; then
  echo "  FAIL: the two Enters did not open deep and return to its parent"; RC=1
elif grep -q "leaving for the connect sheet" "$ALOG"; then
  echo "  FAIL: Enter reached the header's back button"; RC=1
else
  echo "  ok: the keyboard stayed in the pane"; RC=0
fi
kill $APID $DPID 2>/dev/null; wait 2>/dev/null
exit $RC
