#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# The draggable divider between the panes and the transfer queue.
#
# The handle shipped on 2026-09-18 and the first person to use it found what no
# test could see: dragging it *down* gave the queue the height it asked for and
# gave the list none of it. The panel's scroller did not expand, so a `GtkBox`
# kept it at its 80-pixel request inside a pane three times that tall and
# painted the difference as an empty strip under the last job row. Every widget
# was configured correctly and only the allocation disagreed.
#
# So this fills the queue past 80 pixels — a clipped list is the only state in
# which the bug is visible at all — and then drags the handle with a real
# pointer and counts the job rows on screen before and after. A drag that
# reveals no more rows than it started with is the bug, whatever the settings
# file says about the height.
#
# Prints where the screenshots landed; a human reads them too.
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
# shellcheck source=preflight.sh
. "$HERE/preflight.sh"
uitest_preflight "$REPO" || exit 1
uitest_fresh_build "$REPO" || exit 1
WORK=${OWLERY_UITEST_WORK:-/tmp/owlery-uitest}
RUN=$WORK/run; rm -rf "$RUN"; mkdir -p "$RUN/state" "$WORK/shots"
UP=$REPO/spike/rig/sandbox/releases/uploads; rm -rf "${UP:?}"; mkdir -p "$UP"
# Eight of them, because the list has to overflow its floor before a clipped
# list and a short one look different. Small: what is being watched here is the
# layout, not the transfer.
for i in 1 2 3 4 5 6 7 8; do head -c 4096 /dev/urandom > "$UP/file-$i.bin"; done
DLOG=$WORK/daemon.log; ALOG=$WORK/app.log; rm -f "$DLOG" "$ALOG"

geo() { hyprctl clients -j | python3 -c "
import json,sys
for c in json.load(sys.stdin):
    if c['class']=='io.owlery.Owlery':
        print(f\"{c['at'][0]},{c['at'][1]} {c['size'][0]}x{c['size'][1]}\"); break
"; }
settle() { uitest_float_owlery; local last="" n=0; for _ in $(seq 1 400); do g=$(geo); [ -z "$g" ] && continue
  if [ "$g" = "$last" ]; then n=$((n+1)); else n=0; last=$g; fi; [ $n -ge 25 ] && break; done; }
pause() { for _ in $(seq 1 ${1:-200}); do hyprctl clients -j >/dev/null 2>&1; done; }

HOME=$RUN XDG_STATE_HOME=$RUN/state XDG_CONFIG_HOME=$RUN/.config \
  OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config \
  "$REPO/target/debug/owlery-daemon" > "$DLOG" 2>&1 &
DPID=$!
for _ in $(seq 1 300); do grep -q "listening on" "$DLOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
start_app() {
    rm -f "$ALOG"
    HOME=$RUN XDG_CONFIG_HOME=$RUN/.config OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config RUST_LOG=owlery=info \
      "$REPO/target/debug/owlery" spike-direct "$UP" > "$ALOG" 2>&1 &
    APID=$!
    for _ in $(seq 1 400); do grep -q "host key checked" "$ALOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
    settle; wtype -k space
    for _ in $(seq 1 600); do grep -q "connected" "$ALOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
    pause 400; settle
    # **Taller than the window opens, or this test cannot see the bug at all.**
    # The panel's scroller asks for at most 210 logical pixels, so a queue
    # dragged to anything under about 250 is filled by the request alone and
    # looks identical whether the scroller expands or not. The blank strip only
    # appears past that ceiling — which is exactly where the person who
    # reported it had dragged to. A first version of this script drove a
    # 159-pixel drag inside a 620-pixel window, passed against a build with the
    # fix taken back out, and would have been filed as proof.
    # Through `hyprctl repl`, not `hyprctl dispatch`: this Hyprland takes its
    # dispatchers as Lua, and the old `dispatch resizeactive exact 1000 960`
    # line is not an error but a *parse* error printed to stdout, which a script
    # redirecting to /dev/null cannot tell from having worked. It cost two full
    # runs that reported the drag as missing the handle. `vmouse.py` already
    # talks to the compositor this way, for the same reason.
    hyprctl repl "return hl.dispatch(hl.dsp.window.resize({exact=true, x=1000, y=1000}))" >/dev/null
    pause 400; settle
}
start_app

ACTIVE=$(hyprctl activewindow -j | python3 -c "import json,sys;print(json.load(sys.stdin).get('class',''))")
[ "$ACTIVE" = "io.owlery.Owlery" ] || { echo "ABORT: focus is on '$ACTIVE'"; kill $APID $DPID; exit 1; }

# The remote pane, and eight downloads off it: one row each, and finished rows
# stay until somebody clears them, which is what makes the queue tall enough to
# be clipped by the time the drag happens.
wtype -k Tab; pause 100
wtype -k Tab; pause 100
wtype -k Down; pause 120
for _ in 1 2 3 4 5 6 7 8; do wtype -k F5; pause 120; wtype -k Down; pause 60; done
pause 600; settle
grim -g "$(geo)" "$WORK/shots/d0-before.png"; echo "0. eight jobs in a queue at its floor"

GEO=$(geo)
WINX=${GEO%%,*}; REST=${GEO#*,}; WINY=${REST%% *}
WINW=${GEO##* }; WINW=${WINW%%x*}
read -r D0 ROWS0 EXTENT0 <<<"$(python3 "$HERE/queue_shape.py" "$WORK/shots/d0-before.png" \
  | sed 's/[a-z]*=//g' | cut -d' ' -f1-3)"
# The shot is in device pixels and the compositor speaks logical ones, so
# everything measured here has to come back through the monitor's scale before
# it can be pointed at. On the 125% screen this was written on they differ by a
# quarter, which is exactly enough to put a press just off a 6-pixel handle.
SHOTW=$(python3 -c "from PIL import Image;print(Image.open('$WORK/shots/d0-before.png').size[0])")
SCALE=$(python3 -c "print($SHOTW / $WINW)")
HANDLE=$(python3 -c "print(int($WINY + $D0 / $SCALE) + 3)")
MIDX=$((WINX + WINW / 2))
echo "   divider at y=$HANDLE, ${ROWS0} job rows visible, list ${EXTENT0}px"

# Up, because up is the direction that makes the queue bigger — and bigger is
# the direction the bug was in. The paned clamps at the panes' own minimum, so
# what was asked for is not necessarily what was given; the assertion below
# compares the list against the distance the handle actually moved, not against
# this number.
OWLERY_UITEST_SHOTS=$WORK/shots python3 "$HERE/drag_divider.py" "$MIDX" "$HANDLE" -380 "$GEO" d1
pause 400; settle
grim -g "$(geo)" "$WORK/shots/d2-after.png"; echo "1. after dragging the divider up"
read -r D1 ROWS1 EXTENT1 <<<"$(python3 "$HERE/queue_shape.py" "$WORK/shots/d2-after.png" \
  | sed 's/[a-z]*=//g' | cut -d' ' -f1-3)"
echo "   divider at $D1 (was $D0), ${ROWS1} job rows visible, list ${EXTENT1}px"

FAIL=0
MOVED=$((D0 - D1))
if [ "$MOVED" -lt 40 ]; then
    echo "FAIL: the handle did not move ($D0 -> $D1) — the drag missed it"
    FAIL=1
else
    # The whole test, in one comparison. The panel grew by `MOVED`; the list
    # must have grown with it. Four fifths rather than all of it because the
    # last row on screen is usually a part row, and where its edge falls is a
    # matter of how many pixels are left over.
    GREW=$((EXTENT1 - EXTENT0))
    WANT=$((MOVED * 4 / 5))
    if [ "$GREW" -lt "$WANT" ]; then
        echo "FAIL: the divider moved ${MOVED}px and the list grew ${GREW}px."
        echo "      The panel took the height and the list did not: that space is"
        echo "      the blank strip under the last job row."
        FAIL=1
    else
        echo "ok: the handle moved ${MOVED}px and the list grew ${GREW}px with it"
    fi
    if [ "$ROWS1" -le "$ROWS0" ]; then
        echo "FAIL: ${ROWS0} job rows before, ${ROWS1} after — a taller queue showed no more work"
        FAIL=1
    else
        echo "ok: ${ROWS0} job rows before, ${ROWS1} after"
    fi
fi

# And that it is still there next time. The height is written on release, which
# is a thing only a real pointer does.
SETTINGS=$RUN/.config/owlery/settings.json
KEPT=$(python3 -c "
import json,sys
try: print(json.load(open('$SETTINGS')).get('queue_height', 0))
except Exception: print(0)")
if [ "$KEPT" -gt 0 ]; then
    echo "ok: the queue height was remembered as ${KEPT}px"
else
    echo "FAIL: nothing was written to $SETTINGS — the drag will not survive a restart"
    FAIL=1
fi

# The other half of remembering: that the number comes back. The daemon stays
# up and only the window is replaced, which is the restart a person actually
# does — and it is the path with the idle-time restore in it, which cannot run
# before the split has been measured.
kill $APID 2>/dev/null; wait $APID 2>/dev/null
pause 200
start_app
grim -g "$(geo)" "$WORK/shots/d3-restored.png"; echo "2. after closing and reopening the window"
read -r D2 ROWS2 _ <<<"$(python3 "$HERE/queue_shape.py" "$WORK/shots/d3-restored.png" \
  | sed 's/[a-z]*=//g' | cut -d' ' -f1-3)"
# Not "in the same place": this window opens at the size every window opens at,
# because remembering *that* is a separate open item, and a queue of 513 pixels
# does not fit in a 620-pixel window. GTK clamps it, which is right. What must
# be true is that the new window opened with a queue well above the floor — and
# that the clamp was not written down as if the person had asked for it.
FLOOR=$((D0 - 60))
if [ "$D2" -lt "$FLOOR" ]; then
    echo "ok: the new window opened with the divider at $D2, not the floor at $D0"
else
    echo "FAIL: the divider came back at $D2, which is where an undragged window puts it ($D0)"
    FAIL=1
fi
STILL=$(python3 -c "
import json
try: print(json.load(open('$SETTINGS')).get('queue_height', 0))
except Exception: print(0)")
if [ "$STILL" = "$KEPT" ]; then
    echo "ok: the remembered height is still ${STILL}px after a restart that could not fit it"
else
    echo "FAIL: the remembered height went from ${KEPT}px to ${STILL}px without anybody dragging"
    echo "      — a window too short for it wrote its own clamp back over the choice"
    FAIL=1
fi

echo
echo "shots in $WORK/shots"
echo "  d0-before   the queue at its floor, list clipped"
echo "  d2-after    the same queue after the handle moved up"
echo "  d3-restored the next window, at the height the last one was left at"
kill $APID $DPID 2>/dev/null; wait 2>/dev/null
rm -rf "${UP:?}"; mkdir -p "$UP"
exit $FAIL
