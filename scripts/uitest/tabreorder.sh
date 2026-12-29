#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# A tab dragged along the strip lands where it was dropped, and nothing else
# moves.
#
# What a reorder *means* is `tabs_view::moved`, unit-tested to the letter in
# both directions. What only a window can answer is whether the gesture reaches
# it: a tab's button is a drop target for files as well as for tabs, and the
# file path was already there. Two ways this can ship dead with every unit test
# green — the payload read as a file selection, or the 350 ms hover switching
# tabs out from under the pointer so the drop lands on a button that was not
# there when the user aimed. Both are invisible from `cargo test`, and a drop
# hook that was registered before `Tab::show` is how the *last* tab drag
# feature shipped dead (2026-09-05, `tabdrop.sh`).
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
# shellcheck source=preflight.sh
. "$HERE/preflight.sh"
uitest_preflight "$REPO" || exit 1
uitest_fresh_build "$REPO" || exit 1
WORK=${OWLERY_UITEST_WORK:-/tmp/owlery-uitest}
RUN=$WORK/run; rm -rf "$RUN"; mkdir -p "$RUN/state" "$RUN/.config" "$WORK/shots"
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
settle() { local last="" n=0; for _ in $(seq 1 400); do g=$(geo); [ -z "$g" ] && continue
  if [ "$g" = "$last" ]; then n=$((n+1)); else n=0; last=$g; fi; [ $n -ge 25 ] && break; done; }
pause() { for _ in $(seq 1 ${1:-200}); do hyprctl clients -j >/dev/null 2>&1; done; }
await() { local n=$1 pat=$2; for _ in $(seq 1 600); do
  [ "$(grep -c "$pat" "$ALOG" 2>/dev/null)" -ge "$n" ] && return 0; hyprctl clients -j >/dev/null 2>&1; done; return 1; }

HOME=$RUN XDG_STATE_HOME=$RUN/state XDG_CONFIG_HOME=$RUN/.config \
  OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config \
  "$REPO/target/debug/owlery-daemon" > "$DLOG" 2>&1 &
DPID=$!
for _ in $(seq 1 300); do grep -q "listening on" "$DLOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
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

echo "== a second tab, on the same host, at the server's home"
wtype -M ctrl -k t -m ctrl; pause 300; settle
await 2 "tab opened" || { echo "  FAIL: no second tab"; RC=1; }
wtype "spike-direct"; pause 100; wtype -k Return
await 2 "host key checked" || { echo "  FAIL: the sheet did not connect"; RC=1; }
pause 200; settle; wtype -k space
await 2 "connected" || { echo "  FAIL: second tab never connected"; RC=1; }
pause 400; settle

BEFORE=$(title)
echo "== before: the strip is [uploads, home] and '$BEFORE' is current"

echo "== drag the second tab onto the left half of the first"
# The strip's geometry, in logical pixels at 125% scaling, same as `tabdrop.sh`:
# the card's 10px margin plus the strip's 10px padding puts the first tab's
# button at x≈20, and its label — "spike-direct · uploads" at 12px — makes it
# about 170 wide including the close button. So 120 is inside the first tab and
# 250 is inside the second. y=24 is the button row.
#
# HOVER stays at its default 0.7s on purpose: a file drag switches tabs after
# 350ms, and this asserts that a *tab* drag does not. If the strip switches
# here, the drop lands on a button that moved while the user was aiming.
read -r AT _ <<<"$(geo)"; X0=${AT%,*}; Y0=${AT#*,}
OWLERY_UITEST_SHOTS=$WORK/shots python3 "$HERE/drag_to.py" \
  $((X0 + 250)) $((Y0 + 24)) $((X0 + 60)) $((Y0 + 24)) "$(geo)" tr
pause 400; settle

echo "== the strip says the tab moved"
# `tracing`'s pretty format puts ANSI escapes around every `=`, so the fields
# are matched on a stripped copy rather than on the raw line. A grep for
# `from=1` against the coloured log silently never matches, which reads as a
# feature that did not work.
PLAIN=$WORK/app-plain.log
sed -r 's/\x1b\[[0-9;]*m//g' "$ALOG" > "$PLAIN"
if grep -q "tab moved" "$PLAIN"; then
  echo "  ok: $(grep -m1 -o "tab moved.*" "$PLAIN")"
else
  echo "  FAIL: the drop never reached the strip — was it read as a file drag?"; RC=1
fi
grep -q 'from=1 to=0' "$PLAIN" || { echo "  FAIL: moved, but not to the front"; RC=1; }

echo "== reordering did not switch tabs"
# The drag's own pre-click makes the dragged tab current; the reorder must
# leave it that way. A gesture about the buttons must not change which session
# is on screen — and the 350ms hover-switch a *file* drag relies on has to stay
# suppressed, or the drop lands on a button that moved while the user aimed.
T=$(title)
if [ "$T" = "$BEFORE" ]; then
  echo "  ok: still on '$T'"
else
  echo "  FAIL: the strip switched tabs under the drag — was on '$BEFORE', now '$T'"; RC=1
fi

echo "== the new order is what the workspace records"
WS=$RUN/state/owlery/workspace.json
if [ -f "$WS" ]; then
  python3 - "$WS" <<'PY' || RC=1
import json, sys
ws = json.load(open(sys.argv[1]))
tabs = ws.get("tabs", [])
order = [t.get("remote", "") for t in tabs]
print("   order:", order)
if len(order) != 2:
    print("   FAIL: expected two tabs", file=sys.stderr); sys.exit(1)
# The tab that was second is now first, so the server's home comes before
# uploads. Written by the same refresh that renames the tabs, which is the
# point: one path keeps the titles, the window title and this file in step.
if order[0].endswith("uploads"):
    print("   FAIL: the file still has the old order", file=sys.stderr); sys.exit(1)
PY
else
  echo "  FAIL: no workspace file at $WS"; RC=1
fi

echo "shots: $WORK/shots"
kill $APID $DPID 2>/dev/null; wait 2>/dev/null
[ "$RC" = 0 ] && echo "== ok" || echo "== FAILED"
exit $RC
