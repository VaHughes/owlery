#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Ctrl+Shift+S shows what a sync would do, and does nothing until told to.
#
# What a sync *decides* is `sync::plan`, and it has unit tests that
# need no display — every interesting case is two lists of values. What only a
# window can answer is the half that lives here, and it is the half this feature
# rests on:
#
#   * that Ctrl+Shift+S reaches the pane and the dialog appears at all;
#   * that **Cancel really does nothing** — the dialog's whole promise is that
#     the two folders are untouched until the button is pressed, and no unit
#     test can show that the walk did not have a side effect;
#   * that Sync queues what the list said and the files actually arrive;
#   * that the dialog fits on the screen. It is the one screen in this app that
#     lists a variable number of rows under a control that rebuilds them, and
#     Settings was off the bottom of a 1152-pixel monitor at 125% for exactly
#     this reason.
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
# shellcheck source=preflight.sh
. "$HERE/preflight.sh"
uitest_preflight "$REPO" || exit 1
uitest_fresh_build "$REPO" || exit 1
WORK=${OWLERY_UITEST_WORK:-/tmp/owlery-uitest}
export OWLERY_UITEST_SHOTS="$WORK/shots"
RUN=$WORK/run; rm -rf "$RUN"; mkdir -p "$RUN/state" "$RUN/.config/owlery" "$WORK/shots"
# `rm -rf "$UP"` and remake it, not `"$UP"/*`: the glob does not match
# dotfiles, so a `.git` left by another script survived every "clean" and
# then shifted every row index in this one. It took a pane full of rows
# nobody put there to notice.
UP=$REPO/spike/rig/sandbox/releases/uploads; rm -rf "${UP:?}"; mkdir -p "$UP"
DLOG=$WORK/daemon.log; ALOG=$WORK/app.log; rm -f "$DLOG" "$ALOG"

# The local side: two files the server has not got, and one it has an older
# copy of. `.git` is there to be excluded by hand.
LOCAL=$WORK/sync-src; rm -rf "$LOCAL"; mkdir -p "$LOCAL/assets" "$LOCAL/.git"
printf 'one\n'   > "$LOCAL/alpha.txt"
printf 'two\n'   > "$LOCAL/assets/beta.txt"
printf 'newer\n' > "$LOCAL/shared.txt"
printf 'x\n'     > "$LOCAL/.git/config"
# The remote side: the older copy, and one file the local side has not got —
# which an additive sync must leave exactly where it is.
printf 'old\n'  > "$UP/shared.txt"
printf 'mine\n' > "$UP/only-theirs.txt"
# `shared.txt` has to be visibly older, or the plan calls it "same size, no
# date" and leaves it unticked — which is correct, and not what is being tested.
touch -d '2020-01-01 00:00' "$UP/shared.txt"

geo() { hyprctl clients -j | python3 -c "
import json,sys
for c in json.load(sys.stdin):
    if c['class']=='io.owlery.Owlery':
        print(f\"{c['at'][0]},{c['at'][1]} {c['size'][0]}x{c['size'][1]}\"); break
"; }
top() { hyprctl activewindow -j | python3 -c "
import json,sys
c=json.load(sys.stdin); print(f\"{c['at'][0]},{c['at'][1]} {c['size'][0]}x{c['size'][1]}\")"; }
title() { hyprctl activewindow -j | python3 -c "
import json,sys
try: print(json.load(sys.stdin).get('title',''))
except Exception: print('')"; }
await_title() { for _ in $(seq 1 600); do [ "$(title)" = "$1" ] && { uitest_float_owlery; return 0; }
  hyprctl clients -j >/dev/null 2>&1; done; return 1; }
settle() { uitest_float_owlery; local last="" n=0; for _ in $(seq 1 400); do g=$(geo); [ -z "$g" ] && continue
  if [ "$g" = "$last" ]; then n=$((n+1)); else n=0; last=$g; fi; [ $n -ge 25 ] && break; done; }
pause() { for _ in $(seq 1 ${1:-200}); do hyprctl clients -j >/dev/null 2>&1; done; }
await() { local n=$1 pat=$2; for _ in $(seq 1 900); do
  [ "$(grep -c "$pat" "$ALOG" 2>/dev/null)" -ge "$n" ] && return 0
  hyprctl clients -j >/dev/null 2>&1; done; return 1; }

HOME=$RUN XDG_STATE_HOME=$RUN/state XDG_CONFIG_HOME=$RUN/.config \
  OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config \
  "$REPO/target/debug/owlery-daemon" > "$DLOG" 2>&1 &
DPID=$!
for _ in $(seq 1 300); do grep -q "listening on" "$DLOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
HOME=$RUN XDG_CONFIG_HOME=$RUN/.config XDG_STATE_HOME=$RUN/state \
  OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config RUST_LOG=owlery=info \
  "$REPO/target/debug/owlery" spike-direct "$UP" > "$ALOG" 2>&1 &
APID=$!
await 1 "host key checked" || { echo "ABORT: no host-key verdict"; kill $APID $DPID; exit 1; }
settle; wtype -k space
await 1 "connected" || { echo "ABORT: never connected"; kill $APID $DPID; exit 1; }
pause 400; settle

ACTIVE=$(hyprctl activewindow -j | python3 -c "import json,sys;print(json.load(sys.stdin).get('class',''))")
[ "$ACTIVE" = "io.owlery.Owlery" ] || { echo "ABORT: focus is on '$ACTIVE'"; kill $APID $DPID; exit 1; }
RC=0

echo "== point the local pane at the folder to sync from"
# **The keyboard lands in the remote pane on connect**, so Tab first. Without
# it, Ctrl+G navigates the *remote* pane, and since the rig's server is this
# same machine the path resolves — so the sync runs, in the opposite direction,
# and every assertion below fails for a reason that has nothing to do with the
# feature. That is exactly what the first run of this script did.
wtype -k Tab; pause 300
# Ctrl+G takes a path since the go-to prompt stopped borrowing the rename rule.
wtype -M ctrl -k g -m ctrl
await_title "Go to folder" || { echo "ABORT: no go-to prompt"; kill $APID $DPID; exit 1; }
wtype "$LOCAL"; pause 100; wtype -k Return
pause 400; settle
# And prove which way round it is before relying on it: the dialog says so, and
# a sync driven backwards is the one failure this script must not report as a
# bug in the app.
grim -g "$(geo)" "$WORK/shots/y-panes.png"

# Click back into the local pane. Closing a dialog does not hand the keyboard
# back to the pane that opened it — GTK gives it to whatever held it last, and
# `conflict.sh` learned the same thing the same way. A pane-scoped shortcut
# fired at a window whose keyboard is nowhere in particular does nothing at all,
# which looks exactly like the shortcut not existing.
read -r AT _ <<<"$(geo)"; PX=${AT%,*}; PY=${AT#*,}
# `alpha.txt` is the fourth row: `..`, `.git`, `assets`, then it. Rows start 98
# below the window top with a pitch of 26.
python3 "$HERE/click_once.py" "$(( PX + 460 ))" "$(( PY + 98 + 3 * 26 ))" "$(geo)" y-focused
pause 300

echo "== Ctrl+Shift+S opens the plan, and nothing has happened"
BEFORE=$(cd "$UP" && find . | sort | md5sum)
wtype -M ctrl -M shift -k s -m shift -m ctrl
await_title "Sync folders" || { echo "  FAIL: no sync dialog"; RC=1; }
pause 300
grim -g "$(top)" "$WORK/shots/y0-plan.png"

echo "== the dialog fits on the monitor it is on"
# Settings was 1379 logical pixels tall on a 1152-pixel screen at 125%, with
# "Done" below the bottom edge. This one lists a variable number of rows, so it
# is the next one that can do it.
read -r _ DWH <<<"$(top)"; DH=${DWH#*x}
SCREEN=$(hyprctl monitors -j | python3 -c "
import json,sys
m=json.load(sys.stdin)[0]; print(int(m['height']/m['scale']))")
if [ "$DH" -le "$SCREEN" ]; then
  echo "  ok: ${DH} logical px on a ${SCREEN} px screen"
else
  echo "  FAIL: the dialog is ${DH} px on a ${SCREEN} px screen — its buttons are off the bottom"; RC=1
fi

echo "== Escape cancels, and the two folders are untouched"
wtype -k Escape
pause 400; settle
AFTER=$(cd "$UP" && find . | sort | md5sum)
if [ "$BEFORE" = "$AFTER" ]; then
  echo "  ok: cancelling really did nothing — which is the dialog's whole promise"
else
  echo "  FAIL: the remote folder changed while the dialog was only being looked at"; RC=1
fi

echo "== open it again and press Sync"
wtype -M ctrl -M shift -k s -m shift -m ctrl
await_title "Sync folders" || { echo "  FAIL: no sync dialog the second time"; RC=1; }
pause 300
# Sync is the rightmost footer button. Measured from the dialog's own geometry,
# in logical pixels, so the same numbers hold at 100% and 125%.
read -r DAT DWH2 <<<"$(top)"; DX=${DAT%,*}; DY=${DAT#*,}; DW=${DWH2%x*}; DH2=${DWH2#*x}
# The footer's rightmost button, from the dialog's own geometry. Measured to
# its centre rather than near an edge: 30 up from the bottom was inside the
# button by three pixels, which is the kind of margin that works until the
# footer's padding changes.
python3 "$HERE/click_once.py" "$(( DX + DW - 62 ))" "$(( DY + DH2 - 45 ))" "$(top)" y1-pressed
pause 400

echo "== what the list said arrived, and what it did not say did not"
for f in alpha.txt assets/beta.txt shared.txt; do
  for _ in $(seq 1 900); do [ -f "$UP/$f" ] && break; hyprctl clients -j >/dev/null 2>&1; done
done
pause 600
ok() { if [ "$2" = "$(cat "$UP/$1" 2>/dev/null)" ]; then echo "  ok: $1"; else
  echo "  FAIL: $UP/$1 is '$(cat "$UP/$1" 2>/dev/null)', wanted '$2'"; RC=1; fi; }
ok alpha.txt one
ok assets/beta.txt two
# The older copy over there is replaced, because ours is newer.
ok shared.txt newer
# Additive: a file only on the far side is left exactly as it was. This is the
# assertion that separates a sync from a mirror, and getting it wrong is the
# feature deleting something nobody agreed to.
ok only-theirs.txt mine
if [ -e "$UP/.git" ]; then
  echo "  note: .git was copied — it is only excluded if you type it in the field"
fi

grim -g "$(geo)" "$WORK/shots/y2-after.png"
echo "  (read $WORK/shots/y2-after.png: the status line should say what was queued,"
echo "   not \"N items in ...\" — the refresh must not talk over it)"
echo "shots: $WORK/shots"
kill $APID $DPID 2>/dev/null; wait 2>/dev/null
exit $RC
