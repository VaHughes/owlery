#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Replacing some of a batch and keeping the rest.
#
# The property that matters most is the default: the dialog opens with nothing
# ticked, so a user who presses Enter without reading overwrites none of their
# files. That is asserted by reading the files back, not by reading the screen.
set -euo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
# shellcheck source=preflight.sh
. "$HERE/preflight.sh"
uitest_preflight "$REPO" || exit 1
uitest_fresh_build "$REPO" || exit 1
WORK=${OWLERY_UITEST_WORK:-/tmp/owlery-uitest}
export OWLERY_UITEST_SHOTS="$WORK/shots"
mkdir -p "$WORK/shots"
RUN=$(mktemp -d "$WORK/run.XXXXXXXX")
mkdir -p "$RUN/local" "$RUN/state"
mkdir -p "$REPO/spike/rig/sandbox/releases/uploads"
UP=$(mktemp -d "$REPO/spike/rig/sandbox/releases/uploads/conflict.XXXXXXXX")
cleanup() {
    if [ -n "${APID:-}" ]; then kill "$APID" 2>/dev/null || true; fi
    if [ -n "${DPID:-}" ]; then kill "$DPID" 2>/dev/null || true; fi
    wait 2>/dev/null || true
    rm -rf "${UP:?}"
}
trap cleanup EXIT
for f in alpha beta gamma; do
  printf 'NEW %s\n' "$f" > "$RUN/local/$f.txt"
  printf 'OLD %s\n' "$f" > "$UP/$f.txt"
done
DLOG=$WORK/daemon.log; ALOG=$WORK/app.log; rm -f "$DLOG" "$ALOG"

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
# Wait for a dialog to actually be up rather than counting poll iterations.
# Phases that acted on a count passed or failed depending on how busy the
# machine was, which is the least useful kind of test.
await_title() { for _ in $(seq 1 400); do [ "$(title)" = "$1" ] && return 0; done; return 1; }
settle() { uitest_float_owlery; local last="" n=0; for _ in $(seq 1 400); do g=$(geo); [ -z "$g" ] && continue
  if [ "$g" = "$last" ]; then n=$((n+1)); else n=0; last=$g; fi; [ $n -ge 25 ] && break; done; }
pause() { for _ in $(seq 1 ${1:-200}); do hyprctl clients -j >/dev/null 2>&1; done; }
server() { for f in alpha beta gamma; do printf '  %s=%s\n' "$f" "$(tr -d '\n' < "$UP/$f.txt")"; done; }

HOME=$RUN/local XDG_STATE_HOME=$RUN/state XDG_CONFIG_HOME=$RUN/.config \
  OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config \
  "$REPO/target/debug/owlery-daemon" > "$DLOG" 2>&1 &
DPID=$!
for _ in $(seq 1 300); do grep -q "listening on" "$DLOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
HOME=$RUN/local XDG_CONFIG_HOME=$RUN/.config OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config RUST_LOG=owlery=info \
  "$REPO/target/debug/owlery" spike-direct "$UP" > "$ALOG" 2>&1 &
APID=$!
for _ in $(seq 1 400); do grep -q "host key checked" "$ALOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
settle; wtype -k space
for _ in $(seq 1 600); do grep -q "connected" "$ALOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
pause 400; settle

ACTIVE=$(hyprctl activewindow -j | python3 -c "import json,sys;print(json.load(sys.stdin).get('class',''))")
[ "$ACTIVE" = "io.owlery.Owlery" ] || { echo "ABORT: focus is on '$ACTIVE'"; exit 1; }
export OWLERY_PID=$APID
probe() { python3 "$HERE/atspi_probe.py" "$@"; }
click() {
    local g=$1 point=$2 shot=$3 xy x y
    xy=${g% *}
    read -r x y _ <<<"$point"
    python3 "$HERE/click_once.py" "$(( ${xy%,*} + x ))" "$(( ${xy#*,} + y ))" "$g" "$shot"
}
choose() {
    local point
    point=$(probe row alpha.txt)
    click "$(geo)" "$point" "$1"
    if [[ $2 == three ]]; then
        wtype -M shift -k Down -k Down -m shift
    fi
    wtype -k F5
    await_title "Already there"
    settle
    grim -g "$(top)" "$WORK/shots/$1-dialog.png"
}
check_files() {
    local expected=$1
    server
    grep -Fxq "$expected alpha" "$UP/alpha.txt"
    grep -Fxq "OLD beta" "$UP/beta.txt"
    grep -Fxq "OLD gamma" "$UP/gamma.txt"
    test "$(find "$UP" -mindepth 1 -maxdepth 1 | wc -l)" -eq "$2"
}

# Find the controls on the dialog that actually opened. A one-file conflict
# has no checklist and must never count as exercising selective replacement.
choose x1 three
check_files OLD 3
for file in beta gamma; do probe check "$file.txt" "Already there" >/dev/null; done
for _ in {1..12}; do
    [[ $(probe focus "Already there") == alpha.txt ]] && break
    wtype -M shift -k ISO_Left_Tab -m shift
done
[[ $(probe focus "Already there") == alpha.txt ]] || { echo 'FAIL: could not focus alpha.txt'; exit 1; }
wtype -k space
sleep .2
grim -g "$(top)" "$WORK/shots/x2-ticked.png"
point=$(probe buttons "Replace 1 file" "Already there")
click "$(top)" "$point" x3-taken
for _ in {1..100}; do cmp -s "$RUN/local/alpha.txt" "$UP/alpha.txt" && break; sleep .1; done
check_files NEW 3
echo "ok: exactly the ticked file was replaced"

# All three inputs now differ. Enter must leave all three originals intact.
printf 'LATER alpha\n' > "$RUN/local/alpha.txt"
choose x4 three
probe buttons "Skip all of them" "Already there" >/dev/null
wtype -k Return
pause 350
check_files NEW 3
echo "ok: the keyboard default skipped every conflict"

choose x5 one
point=$(probe buttons "Keep both" "Already there")
click "$(top)" "$point" x6-kept-both
for _ in {1..100}; do cmp -s "$RUN/local/alpha.txt" "$UP/alpha (2).txt" && break; sleep .1; done
cmp "$RUN/local/alpha.txt" "$UP/alpha (2).txt"
check_files NEW 4
echo "ok: Keep both preserved the original and saved the new content under another name"
