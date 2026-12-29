#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# A second tab is a second session, and closing it leaves the first alone.
#
# Then it quits with both tabs open and launches again: once to see the sheet
# offer them back, once with the setting on to see them reopen unasked.
#
# Everything a tab *decides* is unit-tested in `tabs_view`. What only a window
# can answer: whether Ctrl+T reaches the strip at all (it is taken in the
# capture phase, ahead of GtkWindow's own Ctrl+Tab binding — a claim about GTK,
# not about our code), whether the sheet in the new tab takes the keyboard,
# whether the second session really works (a file is uploaded through it and
# read back off the server), what the window is *called* while two tabs share a
# host, and whether Ctrl+W closes the tab rather than the window.
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
# shellcheck source=preflight.sh
. "$HERE/preflight.sh"
uitest_preflight "$REPO" || exit 1
uitest_fresh_build "$REPO" || exit 1
WORK=${OWLERY_UITEST_WORK:-/tmp/owlery-uitest}
RUN=$WORK/run; rm -rf "$RUN"; mkdir -p "$RUN/state" "$WORK/shots"
printf 'from the second tab\n' > "$RUN/tabfile.txt"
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
title() { hyprctl activewindow -j | python3 -c "
import json,sys
try: print(json.load(sys.stdin).get('title',''))
except Exception: print('')
"; }
settle() { uitest_float_owlery; local last="" n=0; for _ in $(seq 1 400); do g=$(geo); [ -z "$g" ] && continue
  if [ "$g" = "$last" ]; then n=$((n+1)); else n=0; last=$g; fi; [ $n -ge 25 ] && break; done; }
pause() { for _ in $(seq 1 ${1:-200}); do hyprctl clients -j >/dev/null 2>&1; done; }
# Wait until the active window is called this.
until_title() { for _ in $(seq 1 400); do [ "$(title)" = "$1" ] && return 0; hyprctl clients -j >/dev/null 2>&1; done; return 1; }
# Wait until a log line has appeared N times.
await() { local n=$1 pat=$2; for _ in $(seq 1 600); do
  [ "$(grep -c "$pat" "$ALOG" 2>/dev/null)" -ge "$n" ] && return 0; hyprctl clients -j >/dev/null 2>&1; done; return 1; }

HOME=$RUN XDG_STATE_HOME=$RUN/state XDG_CONFIG_HOME=$RUN/.config \
  OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config \
  "$REPO/target/debug/owlery-daemon" > "$DLOG" 2>&1 &
DPID=$!
for _ in $(seq 1 300); do grep -q "listening on" "$DLOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
# XDG_STATE_HOME as well as HOME — the documented trap, one crate over: the
# workspace file lives in the state dir, and a desktop session exports it.
HOME=$RUN XDG_CONFIG_HOME=$RUN/.config XDG_STATE_HOME=$RUN/state OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config RUST_LOG=owlery=info \
  "$REPO/target/debug/owlery" spike-direct "$UP" > "$ALOG" 2>&1 &
APID=$!
await 1 "host key checked" || { echo "ABORT: no host-key verdict"; kill $APID $DPID; exit 1; }
settle; wtype -k space
await 1 "connected" || { echo "ABORT: first tab never connected"; kill $APID $DPID; exit 1; }
pause 400; settle

ACTIVE=$(hyprctl activewindow -j | python3 -c "import json,sys;print(json.load(sys.stdin).get('class',''))")
[ "$ACTIVE" = "io.owlery.Owlery" ] || { echo "ABORT: focus is on '$ACTIVE'"; kill $APID $DPID; exit 1; }
RC=0

echo "== one tab: the window is named for its host alone"
T1=$(title)
if [ "$T1" = "spike-direct — Owlery" ]; then echo "  ok: '$T1'"; else echo "  FAIL: '$T1'"; RC=1; fi

echo "== Ctrl+T opens a sheet in a second tab, and the sheet has the keyboard"
wtype -M ctrl -k t -m ctrl; pause 300; settle
await 2 "tab opened" || { echo "  FAIL: no second tab"; RC=1; }
wtype "spike-direct"; pause 100; wtype -k Return
await 2 "host key checked" || { echo "  FAIL: the sheet did not connect from the keyboard"; RC=1; }
pause 200; settle; wtype -k space
await 2 "connected" || { echo "  FAIL: second tab never connected"; RC=1; }
pause 400; settle
grim -g "$(geo)" "$WORK/shots/t1-two-tabs.png"

echo "== two tabs on one host are told apart by folder, in the window title too"
# The second tab opened at the server's home — the real one, the rig is not a
# chroot — so Ctrl+G takes it to the same folder as the first, and the title
# has to number them.
# Typed only once the prompt is the active window: typed a moment earlier the
# path goes into the pane as a filter, and the prompt then opens empty.
wtype -M ctrl -k g -m ctrl
until_title "Go to folder" || { echo "  FAIL: Ctrl+G opened no prompt"; RC=1; }
wtype "$UP"; pause 200; wtype -k Return
while [ "$(title)" = "Go to folder" ]; do pause 20; done; pause 600; settle
T2=$(title)
if [ "$T2" = "spike-direct · uploads (2) — Owlery" ]; then echo "  ok: '$T2'"; else echo "  FAIL: '$T2'"; RC=1; fi

echo "== Ctrl+Tab moves along the strip and back"
wtype -M ctrl -k Tab -m ctrl; pause 300; settle
T3=$(title)
if [ "$T3" = "spike-direct · uploads — Owlery" ]; then echo "  ok: '$T3'"; else echo "  FAIL: '$T3'"; RC=1; fi
wtype -M ctrl -k Tab -m ctrl; pause 300; settle
T4=$(title)
if [ "$T4" = "$T2" ]; then echo "  ok: back on '$T4'"; else echo "  FAIL: '$T4'"; RC=1; fi

echo "== the second tab's session transfers: F5 in it lands a file on the server"
wtype -M shift -k Tab -m shift; pause 200   # remote pane -> local pane
wtype "tabfile"; pause 200
wtype -k F5; pause 300
for _ in $(seq 1 600); do [ -f "$UP/tabfile.txt" ] && break; hyprctl clients -j >/dev/null 2>&1; done
if cmp -s "$RUN/tabfile.txt" "$UP/tabfile.txt"; then echo "  ok: uploaded through the second tab"; else echo "  FAIL: nothing arrived"; RC=1; fi
grim -g "$(geo)" "$WORK/shots/t2-uploaded.png"

echo "== quitting with two tabs open writes them down"
WS=$RUN/state/owlery/workspace.json
kill $APID; wait $APID 2>/dev/null
if python3 - "$WS" "$UP" <<'PY'
import json,sys
ws=json.load(open(sys.argv[1]))
tabs=ws["tabs"]
assert len(tabs)==2, tabs
assert all(t["host"]=="spike-direct" and t["remote"]==sys.argv[2] for t in tabs), tabs
assert ws["current"]==1, ws
PY
then echo "  ok: two tabs, the second current"; else echo "  FAIL: $WS is not what was open"; RC=1; fi

echo "== the next launch offers them on the sheet, and waits"
ALOG2=$WORK/app2.log; rm -f "$ALOG2"
HOME=$RUN XDG_CONFIG_HOME=$RUN/.config XDG_STATE_HOME=$RUN/state OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config RUST_LOG=owlery=info \
  "$REPO/target/debug/owlery" > "$ALOG2" 2>&1 &
APID=$!
ALOG=$ALOG2
await 1 "offering last time's tabs" || { echo "  FAIL: the sheet offered nothing"; RC=1; }
pause 400; settle
grim -g "$(geo)" "$WORK/shots/t3-offer.png"
if grep -q "host key checked" "$ALOG2"; then echo "  FAIL: connected without being asked"; RC=1; else echo "  ok: offered, nothing connected"; fi
kill $APID; wait $APID 2>/dev/null

echo "== with the setting on, they reopen without asking"
mkdir -p "$RUN/.config/owlery"; printf '{"reopen_tabs": true}\n' > "$RUN/.config/owlery/settings.json"
ALOG3=$WORK/app3.log; rm -f "$ALOG3"
HOME=$RUN XDG_CONFIG_HOME=$RUN/.config XDG_STATE_HOME=$RUN/state OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config RUST_LOG=owlery=info \
  "$REPO/target/debug/owlery" > "$ALOG3" 2>&1 &
APID=$!
ALOG=$ALOG3
await 2 "host key checked" || { echo "  FAIL: not both tabs checked their host key"; RC=1; }
pause 400; settle
# Restoring verifies both keys and proceeds only for already trusted keys.
# No Space/Connect is sent: those keys would conceal a missing auto-restore.
await 2 "connected" || { echo "  FAIL: trusted tabs did not reconnect automatically"; RC=1; }
pause 300; settle
wtype -M ctrl -k Tab -m ctrl; pause 400; settle
T7=$(title)
if [ "$T7" = "spike-direct · uploads — Owlery" ]; then echo "  ok: both back, on '$T7'"; else echo "  FAIL: '$T7'"; RC=1; fi
grim -g "$(geo)" "$WORK/shots/t4-restored.png"

echo "== Ctrl+W closes the tab, not the window, and the first tab is still there"
wtype -M ctrl -k w -m ctrl; pause 400; settle
await 1 "tab closed" || { echo "  FAIL: the tab did not close"; RC=1; }
T5=$(title)
if [ "$T5" = "spike-direct — Owlery" ]; then echo "  ok: '$T5'"; else echo "  FAIL: '$T5'"; RC=1; fi
if kill -0 $APID 2>/dev/null; then echo "  ok: the window is still open"; else echo "  FAIL: Ctrl+W closed the application"; RC=1; fi
if grep -q "leaving for the connect sheet" "$ALOG"; then echo "  FAIL: the first session was dropped"; RC=1; fi
grim -g "$(geo)" "$WORK/shots/t5-one-tab-again.png"

echo "== Ctrl+W on the last tab goes back to the sheet rather than closing"
wtype -M ctrl -k w -m ctrl; pause 400; settle
await 1 "last tab closed" || { echo "  FAIL: the last tab did not return to the sheet"; RC=1; }
if kill -0 $APID 2>/dev/null; then echo "  ok: still open, on the sheet"; else echo "  FAIL: closed the application"; RC=1; fi
T6=$(title)
if [ "$T6" = "Owlery" ]; then echo "  ok: '$T6'"; else echo "  FAIL: '$T6'"; RC=1; fi
pause 200
if python3 -c "import json,sys; sys.exit(0 if json.load(open('$WS'))['tabs']==[] else 1)"; then
  echo "  ok: closing every tab wrote an empty workspace"; else echo "  FAIL: closed tabs are still on disk"; RC=1; fi

echo "shots: $WORK/shots"
kill $APID $DPID 2>/dev/null; wait 2>/dev/null
exit $RC
