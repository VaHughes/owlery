#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# The Up button, pressed with a real pointer, on both panes.
#
# `go_up` is one function behind the button, the `..` row and Backspace, and the
# header's width is pinned by a real-GTK allocation test. What neither can say is
# whether a *click* reaches the button — whether it is on top of whatever else
# shares that strip of header, whether it is sensitive when it should be and
# dead at the root, and where the keyboard is left afterwards. Those are facts
# about a mapped window and a pointer, so this script has both.
#
# How it knows what happened, because a screenshot cannot: two folders full of
# similar files draw alike, and a click that landed on nothing looks like a click
# that went up into a folder with the same rows. So every move is read back from
# the app log (`pane listed`, one line per listing that lands, with the side and
# the path) and every state from the AT-SPI tree (`atspi_probe.py`): which Up is
# sensitive, what its tooltip says, whether the type-ahead chip is showing.
#
# **Every negative check stands behind a positive one.** "Clicking Up at the root
# changed nothing" is only worth saying after a click on the same button was seen
# to move the pane — otherwise it passes for a pointer that never arrived.
#
# The local pane opens at $HOME, which here is $RUN, so the way to the root is a
# few clicks long and every step's destination is known in advance.
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
# shellcheck source=preflight.sh
. "$HERE/preflight.sh"
uitest_preflight "$REPO" || exit 1
uitest_fresh_build "$REPO" || exit 1
python3 -c "import gi; gi.require_version('Atspi','2.0')" 2>/dev/null \
  || { echo "ABORT: python3-gobject with Atspi 2.0 is needed to read the window"; exit 1; }

WORK=${OWLERY_UITEST_WORK:-/tmp/owlery-uitest}
export OWLERY_UITEST_SHOTS="$WORK/shots"
RUN=$WORK/run; rm -rf "$RUN"; mkdir -p "$RUN/state" "$RUN/.config" "$WORK/shots"
# `rm -rf "$UP"` and remake it, not `"$UP"/*` — see navigate.sh.
UP=$REPO/spike/rig/sandbox/releases/uploads; rm -rf "${UP:?}"; mkdir -p "$UP"
printf 'up\n' > "$UP/up-marker.txt"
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
# Checked before every keystroke, not once: focus can leave mid-run, and the
# keys then go into whatever took it.
focused() {
  local a; a=$(hyprctl activewindow -j | python3 -c "import json,sys;print(json.load(sys.stdin).get('class',''))")
  [ "$a" = "io.owlery.Owlery" ] || { echo "ABORT: focus is on '$a', not Owlery — stopping before typing into it"; exit 1; }
}
probe() { OWLERY_PID=$APID python3 "$HERE/atspi_probe.py" "$@"; }
# The log, without the colour codes tracing may put round field names.
log() { sed 's/\x1b\[[0-9;]*m//g' "$ALOG"; }
listings() { log | grep -c "pane listed side=$1 " ; }
# Wait (5 s at most) for a non-refresh listing of side $1 at exactly $2.
await_listing() {
  local deadline=$((SECONDS + 5))
  while [ $SECONDS -lt $deadline ]; do
    log | grep -qE "pane listed side=$1 path=$(printf '%s' "$2" | sed 's/[][\.*^$]/\\&/g') refresh=false$" && return 0
    pause 20
  done
  return 1
}
# A click at window-relative (x, y). Origin re-read every time: the window can
# be moved by the compositor between steps, and a stale origin is a click on
# the wrong widget that reads as the widget being broken.
click() {
  local g xy; g=$(geo); xy=${g% *}
  python3 "$HERE/click_once.py" "$(( ${xy%,*} + $1 ))" "$(( ${xy#*,} + $2 ))" "$g" "$3" "${4:-left}" >/dev/null
}
# The Up buttons, left (local) first: "cx cy sensitive tooltip".
up_local() { probe buttons Up | sed -n 1p; }
up_remote() { probe buttons Up | sed -n 2p; }
field() { echo "$1" | cut -d' ' -f"$2"; }
desc() { echo "$1" | cut -d' ' -f4-; }

HOME=$RUN XDG_STATE_HOME=$RUN/state XDG_CONFIG_HOME=$RUN/.config \
  OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config \
  "$REPO/target/debug/owlery-daemon" > "$DLOG" 2>&1 &
DPID=$!
trap 'kill ${APID:-} $DPID 2>/dev/null; wait 2>/dev/null; rm -rf "${UP:?}"; mkdir -p "$UP"' EXIT
for _ in $(seq 1 300); do grep -q "listening on" "$DLOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
grep -q "listening on" "$DLOG" || { echo "ABORT: the daemon never claimed the bus"; tail -5 "$DLOG"; exit 1; }

HOME=$RUN XDG_CONFIG_HOME=$RUN/.config XDG_STATE_HOME=$RUN/state \
  OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config RUST_LOG=owlery=info \
  "$REPO/target/debug/owlery" spike-direct "$UP" > "$ALOG" 2>&1 &
APID=$!
for _ in $(seq 1 400); do grep -q "host key checked" "$ALOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
grep -q "host key checked" "$ALOG" || { echo "ABORT: the host-key screen never appeared"; tail -5 "$ALOG"; exit 1; }
settle; focused; wtype -k space
for _ in $(seq 1 600); do grep -q "connected" "$ALOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
grep -q "connected" "$ALOG" || { echo "ABORT: never connected, so there is no pane to test"; tail -5 "$ALOG"; exit 1; }
pause 400; settle
focused

# The probe's coordinates are only as good as its agreement with the
# compositor about where the window's (0, 0) is and how big it is.
G=$(geo); WH=${G#* }
read -r RX RY RW RH < <(probe root) || { echo "ABORT: the window is not on the AT-SPI bus"; exit 1; }
if [ "$RX" -ne 0 ] || [ "$RY" -ne 0 ] || [ $(( RW - ${WH%x*} )) -gt 4 ] || [ $(( ${WH%x*} - RW )) -gt 4 ] \
   || [ $(( RH - ${WH#*x} )) -gt 4 ] || [ $(( ${WH#*x} - RH )) -gt 4 ]; then
  echo "ABORT: AT-SPI says the window is $RX,$RY ${RW}x$RH; the compositor says $WH."
  echo "       Window-relative points would miss, so nothing below would mean anything."
  exit 1
fi

RC=0
LOCAL_HERE=$RUN
REMOTE_HERE=$(realpath "$UP")
grim -g "$(geo)" "$WORK/shots/u1-start.png"

echo "== both panes have an Up, and both can be pressed"
L=$(up_local); R=$(up_remote)
if [ -z "$L" ] || [ -z "$R" ]; then
  echo "  FAIL: expected two Up buttons, found: $(probe buttons Up 2>&1 | tr '\n' ';')"; exit 1
fi
if [ "$(field "$L" 1)" -ge "$(field "$R" 1)" ]; then
  echo "  FAIL: the two Up buttons are not left and right of each other: '$L' / '$R'"; exit 1
fi
[ "$(field "$L" 3)" = yes ] && [ "$(field "$R" 3)" = yes ] \
  && echo "  ok: both sensitive" || { echo "  FAIL: local '$L', remote '$R'"; RC=1; }
# The button describes its destination to both pointer and screen reader users.
check_tip() {
  if [ "$2" = "$3" ]; then echo "  ok: $1 says '$2'"
  else echo "  FAIL: $1 says '$2', expected '$3'"; RC=1; fi
}
check_tip "local tooltip" "$(desc "$L")" "Up one folder to $(dirname "$LOCAL_HERE")"
check_tip "remote tooltip" "$(desc "$R")" "Up one folder to $(dirname "$REMOTE_HERE")"

echo "== one click on the local Up goes up one folder, and only the local pane moves"
BEFORE_L=$(listings Local); BEFORE_R=$(listings Remote)
click "$(field "$L" 1)" "$(field "$L" 2)" u2-local-up
TARGET=$(dirname "$LOCAL_HERE")
if await_listing Local "$TARGET"; then
  echo "  ok: the local pane is at $TARGET"; LOCAL_HERE=$TARGET
else
  echo "  FAIL: no local listing of $TARGET. Last listings:"; log | grep "pane listed" | tail -3
  exit 1
fi
pause 200
[ "$(listings Local)" -eq $((BEFORE_L + 1)) ] && [ "$(listings Remote)" -eq "$BEFORE_R" ] \
  && echo "  ok: exactly one listing, on the local side" \
  || { echo "  FAIL: listings went local $BEFORE_L→$(listings Local), remote $BEFORE_R→$(listings Remote)"; RC=1; }

echo "== after the click, the keyboard still answers in the pane"
# A button takes the keyboard when clicked. If it keeps it, typing a name, the
# arrows and Backspace all stop working in a window whose whole shape is
# keyboard-first, and nothing on screen says why. The type-ahead chip is drawn
# by the pane's own key handler, so it showing is proof the keys reached it.
focused; wtype "ru"; pause 300
if probe label "ru"; then echo "  ok: typing after the click reached the pane"
else echo "  FAIL: typed 'ru' after clicking Up and the pane did not see it (the button kept the keyboard?)"; RC=1; fi
focused; wtype -k Escape; pause 200

echo "== with type-ahead text showing, Up goes straight up rather than eating the text"
# Give the local pane the keyboard the reliable way: click one of its rows.
ROW=$(probe row run) || { echo "  FAIL: no 'run' row in the local pane at $LOCAL_HERE"; exit 1; }
click "$(field "$ROW" 1)" "$(field "$ROW" 2)" u3-row-picked
focused; wtype "zq"; pause 300
if ! probe label "zq"; then
  echo "  FAIL: the chip never showed 'zq', so this phase cannot say anything"; RC=1
else
  echo "  ok: the chip shows 'zq'"
  grim -g "$(geo)" "$WORK/shots/u4-typed.png"
  BEFORE_L=$(listings Local)
  L=$(up_local)
  click "$(field "$L" 1)" "$(field "$L" 2)" u5-up-with-text
  TARGET=$(dirname "$LOCAL_HERE")
  if await_listing Local "$TARGET"; then
    echo "  ok: went straight up to $TARGET"; LOCAL_HERE=$TARGET
  else
    echo "  FAIL: one click with text typed did not reach $TARGET"; RC=1
  fi
  pause 200
  if probe label "zq"; then echo "  FAIL: the chip still shows 'zq' in the new folder"; RC=1
  else echo "  ok: the chip is gone"; fi
  [ "$(listings Local)" -eq $((BEFORE_L + 1)) ] || { echo "  FAIL: expected one listing, saw $(( $(listings Local) - BEFORE_L ))"; RC=1; }
fi

echo "== up to the root, where the button stops"
for _ in 1 2 3 4 5 6 7 8 9 10; do
  [ "$LOCAL_HERE" = "/" ] && break
  L=$(up_local)
  [ "$(field "$L" 3)" = yes ] || { echo "  FAIL: Up is dead at $LOCAL_HERE, which has a parent"; RC=1; break; }
  click "$(field "$L" 1)" "$(field "$L" 2)" u6-climbing
  TARGET=$(dirname "$LOCAL_HERE")
  await_listing Local "$TARGET" || { echo "  FAIL: no listing of $TARGET"; RC=1; break; }
  LOCAL_HERE=$TARGET
done
pause 200
L=$(up_local)
grim -g "$(geo)" "$WORK/shots/u7-root.png"
if [ "$LOCAL_HERE" = "/" ] && [ "$(field "$L" 3)" = no ]; then
  echo "  ok: at / the local Up is insensitive"
else
  echo "  FAIL: at '$LOCAL_HERE' the local Up reads '$L'"; RC=1
fi
check_tip "root tooltip" "$(desc "$L")" "Already at the filesystem root"
BEFORE_L=$(listings Local)
click "$(field "$L" 1)" "$(field "$L" 2)" u8-dead-click
pause 400
[ "$(listings Local)" -eq "$BEFORE_L" ] && echo "  ok: clicking it at the root did nothing" \
  || { echo "  FAIL: a click on the dead button listed something"; RC=1; }

echo "== the remote Up goes up on the server"
BEFORE_L=$(listings Local)
R=$(up_remote)
click "$(field "$R" 1)" "$(field "$R" 2)" u9-remote-up
TARGET=$(dirname "$REMOTE_HERE")
if await_listing Remote "$TARGET"; then echo "  ok: the remote pane is at $TARGET"
else echo "  FAIL: no remote listing of $TARGET"; log | grep "pane listed" | tail -3; RC=1; fi
pause 200
[ "$(listings Local)" -eq "$BEFORE_L" ] && echo "  ok: the local pane stayed where it was" \
  || { echo "  FAIL: the local pane moved too"; RC=1; }
R=$(up_remote)
check_tip "remote tooltip after going up" "$(desc "$R")" "Up one folder to $(dirname "$TARGET")"
grim -g "$(geo)" "$WORK/shots/u10-remote-up.png"

echo
echo "shots in $WORK/shots (u1–u10)"
exit $RC
