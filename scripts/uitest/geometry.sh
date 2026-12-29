#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# The window comes back the size it was left, and only a size somebody chose
# is remembered.
#
# `window_size::record` and `window_size::restore` decide what is kept and
# what a launch asks for, and are unit-tested to the letter. What none of those
# tests can see is what this desktop actually tells GTK, which is where the
# first version of the feature was wrong without a single test noticing:
# Hyprland reports every window maximized and tiled from map to close, so a
# window recorded "maximized" on every launch and never a size. The feature
# now detects that (the fixed-size connect card being called maximized) and
# records nothing on such a compositor. So on this machine this script checks:
#
#   * the card is never recorded;
#   * the compositor's noise is recognized, and nothing at all is written —
#     not after a float, not after a resize, not after the focus moves away
#     and back (a focus change notifies the same way a resize does, and was
#     the path by which a clamped size would have been written back);
#   * a size saved elsewhere is still restored, and one too big for this
#     monitor is clamped to it less the margin for its bars — read against
#     GTK's real monitor, not a number in a test.
#
# **What it cannot check here** is recording itself: that a floating size the
# user moved to is written, maximized is remembered, a tile is not. Those need
# a compositor whose states are true, and `geometry-honest.sh mutter|kwin`
# checks them on GNOME's and KDE's, headless; this script says so rather than
# passing in their place.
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
DLOG=$WORK/daemon.log; ALOG=$WORK/app.log; rm -f "$DLOG" "$WORK"/app*.log
SIZEFILE=$RUN/state/owlery/window.json
RC=0
APID=""

client() { hyprctl clients -j | python3 -c "
import json,sys
for c in json.load(sys.stdin):
    if c['class']=='io.owlery.Owlery' and c['title'] != '':
        print(c['$1'] if not isinstance(c['$1'], list) else ' '.join(map(str, c['$1']))); break
"; }
geo() { hyprctl clients -j | python3 -c "
import json,sys
for c in json.load(sys.stdin):
    if c['class']=='io.owlery.Owlery':
        print(f\"{c['at'][0]},{c['at'][1]} {c['size'][0]}x{c['size'][1]}\"); break
"; }
settle() { local last="" n=0; for _ in $(seq 1 400); do g=$(geo); [ -z "$g" ] && continue
  if [ "$g" = "$last" ]; then n=$((n+1)); else n=0; last=$g; fi; [ $n -ge 25 ] && break; done; }
# Elapsed time, not poll counts: the write is debounced and the restore settles
# for a second and a half, and a loop of hyprctl calls is not a clock.
wait_s() { local until=$(( $(date +%s) + $1 )); while [ "$(date +%s)" -lt "$until" ]; do hyprctl clients -j >/dev/null 2>&1; done; }
await() { local pat=$1 secs=${2:-20} until; until=$(( $(date +%s) + secs ))
  while [ "$(date +%s)" -lt "$until" ]; do grep -q "$pat" "$ALOG" 2>/dev/null && return 0; hyprctl clients -j >/dev/null 2>&1; done; return 1; }
focused() { [ "$(hyprctl activewindow -j | python3 -c "import json,sys;print(json.load(sys.stdin).get('class',''))")" = "io.owlery.Owlery" ]; }
# A window that has just mapped is not always focused yet; wait for it, briefly.
await_focus() { local until=$(( $(date +%s) + 5 )); while [ "$(date +%s)" -lt "$until" ]; do focused && return 0; done; return 1; }
dsp() { hyprctl repl "return hl.dispatch(hl.dsp.window.$1)" >/dev/null; }
# A field of the size file, or "none" when there is no file.
saved() { python3 -c "
import json,sys
try: print(json.load(open('$SIZEFILE')).get('$1'))
except FileNotFoundError: print('none')
"; }
# The app log without the color codes tracing puts round field names.
clean() { sed 's/\x1b\[[0-9;]*m//g' "$ALOG"; }
check() { if [ "$2" = "$3" ]; then echo "  ok: $1 = $3"; else echo "  FAIL: $1 is '$2', expected '$3'"; RC=1; fi; }
cleanup() { [ -n "$APID" ] && kill "$APID" 2>/dev/null; kill "$DPID" 2>/dev/null; wait 2>/dev/null; }
trap cleanup EXIT

HOME=$RUN XDG_STATE_HOME=$RUN/state XDG_CONFIG_HOME=$RUN/.config \
  OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config \
  "$REPO/target/debug/owlery-daemon" > "$DLOG" 2>&1 &
DPID=$!
for _ in $(seq 1 300); do grep -q "listening on" "$DLOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done

# Launch, accept the host key, and wait for the browser. Each launch gets its
# own log so a line from the last run cannot satisfy this one.
launch() {
  ALOG=$WORK/app$1.log
  HOME=$RUN XDG_CONFIG_HOME=$RUN/.config XDG_STATE_HOME=$RUN/state \
    OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config RUST_LOG=owlery=info \
    "$REPO/target/debug/owlery" ${2:+spike-direct "$UP"} > "$ALOG" 2>&1 &
  APID=$!
  [ -z "${2:-}" ] && { wait_s 3; return 0; }
  await "host key checked" 30 || { echo "ABORT: no host-key verdict"; exit 1; }
  settle
  await_focus || { echo "ABORT: focus is on $(hyprctl activewindow -j | python3 -c "import json,sys;print(json.load(sys.stdin).get('class',''))")"; exit 1; }
  wtype -k space
  await "connected" 30 || { echo "ABORT: never connected"; exit 1; }
  await "restoring the window size" 10 || { echo "  FAIL: the browser never restored a size"; RC=1; }
  # The restore's settling time, the debounce, and the look after settling.
  wait_s 4; settle
}
quit() { kill "$APID" 2>/dev/null; wait "$APID" 2>/dev/null; APID=""; wait_s 1; }

# Every monitor's clamp, since the window may open on either.
CLAMPS=$(hyprctl monitors -j | python3 -c "
import json,sys
for m in json.load(sys.stdin):
    print(f\"width={round(m['width']/m['scale'])-64} height={round(m['height']/m['scale'])-64}\")")
echo "clamps this desktop can produce: $(echo "$CLAMPS" | paste -sd'|' -)"

# Focus another window and come back: a `state` notification with no size
# change. Only ever our own window is typed into afterwards.
focus_away_and_back() {
  local other; other=$(hyprctl clients -j | python3 -c "
import json,sys
for c in json.load(sys.stdin):
    if c['class']!='io.owlery.Owlery' and c['workspace']['id']>0:
        print(c['address']); break")
  [ -n "$other" ] && hyprctl repl "return hl.dispatch(hl.dsp.focus({ window = \"address:$other\" }))" >/dev/null
  wait_s 1
  hyprctl repl 'return hl.dispatch(hl.dsp.focus({ window = "class:^io[.]owlery[.]Owlery$" }))' >/dev/null
  wait_s 2
}

echo "== the connect card is never remembered"
launch 0
quit
check "size file after a launch that never left the sheet" "$(saved width)" "none"

echo "== a first browser opens at the first size, and this compositor's states are seen for noise"
launch 1 host
clean | grep "restoring the window size" | tail -1
clean | grep -q "width=1000 height=620 maximize=false" && echo "  ok: nothing saved, so 1000x620" \
  || { echo "  FAIL: the first restore did not ask for 1000x620"; RC=1; }
clean | grep -q "states mean nothing" && echo "  ok: the card being called maximized was noticed" \
  || { echo "  FAIL: the compositor's maximized card went unnoticed"; RC=1; }
check "nothing written for a maximized-by-rule window" "$(saved width)" "none"
grim -g "$(geo)" "$WORK/shots/g1-first.png"

echo "== floated, resized and refocused: still nothing, because nothing here can be believed"
await_focus || { echo "ABORT: focus left Owlery"; exit 1; }
[ "$(client fullscreen)" != "0" ] && { dsp 'fullscreen({ mode = "maximized" })'; wait_s 1; }
[ "$(client floating)" = "False" ] && { dsp 'float({ action = "toggle" })'; wait_s 1; }
dsp 'resize({ exact = true, x = 1234, y = 777 })'
wait_s 2; settle
echo "  compositor: floating=$(client floating) fullscreen=$(client fullscreen) size=$(client size)"
focus_away_and_back
check "size file" "$(saved width)" "none"
grim -g "$(geo)" "$WORK/shots/g2-floating.png"
quit

echo "== a size saved elsewhere is restored here"
mkdir -p "$(dirname "$SIZEFILE")"
printf '{"width": 1234, "height": 777, "maximized": false}\n' > "$SIZEFILE"
BEFORE=$(md5sum < "$SIZEFILE")
launch 2 host
clean | grep "restoring the window size" | tail -1
clean | grep -q "width=1234 height=777 maximize=false" && echo "  ok: asked for 1234x777" \
  || { echo "  FAIL: the restore did not ask for what was saved"; RC=1; }
await_focus || { echo "ABORT: focus left Owlery"; exit 1; }
[ "$(client fullscreen)" != "0" ] && { dsp 'fullscreen({ mode = "maximized" })'; wait_s 1; }
[ "$(client floating)" = "False" ] && { dsp 'float({ action = "toggle" })'; wait_s 2; }
settle
# Observed 2026-10-31: 763x493, not 1234x777. Hyprland chooses a floated
# window's size itself, so a restored size does not reach the screen here either.
echo "  floated, the compositor gives it: $(client size)  (observation, not a check)"
focus_away_and_back
[ "$(md5sum < "$SIZEFILE")" = "$BEFORE" ] && echo "  ok: the saved size was left alone" \
  || { echo "  FAIL: the file changed: $(cat "$SIZEFILE")"; RC=1; }
grim -g "$(geo)" "$WORK/shots/g3-restored.png"
quit

echo "== a size from a bigger screen is clamped here, and the clamp is not written back"
printf '{"width": 5000, "height": 3000, "maximized": false}\n' > "$SIZEFILE"
BEFORE=$(md5sum < "$SIZEFILE")
launch 3 host
LINE=$(grep "restoring the window size" "$ALOG" | tail -1 | sed 's/\x1b\[[0-9;]*m//g')
echo "$LINE"
HIT=""; while read -r c; do case "$LINE" in *"$c"*) HIT=$c;; esac; done <<< "$CLAMPS"
[ -n "$HIT" ] && echo "  ok: clamped to a monitor less its margin ($HIT)" \
  || { echo "  FAIL: not clamped to either monitor"; RC=1; }
focus_away_and_back
[ "$(md5sum < "$SIZEFILE")" = "$BEFORE" ] && echo "  ok: 5000x3000 survives the clamp and a focus change" \
  || { echo "  FAIL: the clamp was written back: $(cat "$SIZEFILE")"; RC=1; }
quit

echo
echo "not checked on this compositor: recording a chosen size, maximized, tiles —"
echo "those need truthful window states: ./scripts/uitest/geometry-honest.sh mutter|kwin."
echo "shots in $WORK/shots (g1 first launch, g2 floating, g3 restored)"
exit $RC
