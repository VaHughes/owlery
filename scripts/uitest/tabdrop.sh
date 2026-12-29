#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# A file dragged from one tab's local pane onto another tab's button is sent to
# that tab's remote folder — and hovering the button on the way switches to it.
#
# What a drop on a tab *means* is `drag::onto_tab`, unit-tested. What only a
# window can answer is whether the drop reaches it at all: the hook is set on
# the tab by the browser, and `Tab::show` clears the hooks of the screen it
# replaces — so a hook registered before `show` is gone before the first drop.
# That is how the feature shipped dead, with every unit test green; a real
# pointer found it on 2026-09-05.
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
# shellcheck source=preflight.sh
. "$HERE/preflight.sh"
uitest_preflight "$REPO" || exit 1
uitest_fresh_build "$REPO" || exit 1
WORK=${OWLERY_UITEST_WORK:-/tmp/owlery-uitest}
# `.config` made up front: the app creates it on its first save, and a run that
# saved nothing yet lists one row fewer, which puts the pointer on empty space.
RUN=$WORK/run; rm -rf "$RUN"; mkdir -p "$RUN/state" "$RUN/.config" "$WORK/shots"
printf 'dropped on a tab\n' > "$RUN/dropped.txt"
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
settle() { local last="" n=0; for _ in $(seq 1 400); do g=$(geo); [ -z "$g" ] && continue
  if [ "$g" = "$last" ]; then n=$((n+1)); else n=0; last=$g; fi; [ $n -ge 25 ] && break; done; }
pause() { for _ in $(seq 1 ${1:-200}); do hyprctl clients -j >/dev/null 2>&1; done; }
await() { local n=$1 pat=$2; for _ in $(seq 1 600); do
  [ "$(grep -c "$pat" "$ALOG" 2>/dev/null)" -ge "$n" ] && return 0; hyprctl clients -j >/dev/null 2>&1; done; return 1; }

# Different aliases on the same disposable server let the queue prove which
# session was used, even when a wrong-host upload passes the byte check.
CONFIG=$RUN/.config/ssh_config
sed 's/^Host spike-direct$/Host spike-direct spike-second/' "$REPO/spike/rig/ssh_config" > "$CONFIG"
chmod 600 "$CONFIG"
HOME=$RUN XDG_STATE_HOME=$RUN/state XDG_CONFIG_HOME=$RUN/.config \
  OWLERY_SSH_CONFIG=$CONFIG \
  "$REPO/target/debug/owlery-daemon" > "$DLOG" 2>&1 &
DPID=$!
for _ in $(seq 1 300); do grep -q "listening on" "$DLOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
HOME=$RUN XDG_CONFIG_HOME=$RUN/.config XDG_STATE_HOME=$RUN/state OWLERY_SSH_CONFIG=$CONFIG RUST_LOG=owlery=info \
  "$REPO/target/debug/owlery" spike-direct "$UP" > "$ALOG" 2>&1 &
APID=$!
await 1 "host key checked" || { echo "ABORT: no host-key verdict"; kill $APID $DPID; exit 1; }
settle; wtype -k space
await 1 "connected" || { echo "ABORT: first tab never connected"; kill $APID $DPID; exit 1; }
pause 400; settle

ACTIVE=$(hyprctl activewindow -j | python3 -c "import json,sys;print(json.load(sys.stdin).get('class',''))")
[ "$ACTIVE" = "io.owlery.Owlery" ] || { echo "ABORT: focus is on '$ACTIVE'"; kill $APID $DPID; exit 1; }
RC=0

echo "== a second tab on another alias"
mkdir -p "$WORK/secondary"
HOME=$RUN XDG_STATE_HOME=$RUN/state XDG_CONFIG_HOME=$RUN/.config OWLERY_SSH_CONFIG=$CONFIG \
  "$REPO/target/debug/owlery" spike-second "$WORK/secondary"
await 2 "tab opened" || { echo "  FAIL: no second tab"; RC=1; }
await 2 "host key checked" || { echo "  FAIL: second host was not checked"; RC=1; }
pause 200; settle; wtype -k space
await 2 "connected" || { echo "  FAIL: second tab never connected"; RC=1; }
pause 400; settle
T=$(title)
[ "$T" = "spike-second — Owlery" ] || { echo "  FAIL: second tab is '$T'"; RC=1; }

echo "== drag dropped.txt from this tab's local pane onto the first tab's button"
# The first launch may add hidden directories which move the file row.
ROW=$(OWLERY_PID=$APID python3 "$HERE/atspi_probe.py" row dropped.txt) || {
  echo "FAIL: the local file is missing"; kill "$APID" "$DPID"; exit 1;
}
read -r RX RY _ <<<"$ROW"
read -r AT _ <<<"$(geo)"; X0=${AT%,*}; Y0=${AT#*,}
OWLERY_UITEST_SHOTS=$WORK/shots python3 "$HERE/drag_to.py" \
  $((X0 + RX)) $((Y0 + RY)) $((X0 + 65)) $((Y0 + 24)) "$(geo)" td
for _ in $(seq 1 600); do [ -f "$UP/dropped.txt" ] && break; hyprctl clients -j >/dev/null 2>&1; done
pause 300; settle

echo "== hovering the button switched to that tab before the drop"
T=$(title)
if [ "$T" = "spike-direct — Owlery" ]; then echo "  ok: on '$T'"; else echo "  FAIL: on '$T'"; RC=1; fi

echo "== the drop reached the browser, and the file is in that tab's folder"
if grep -q "dropped on a tab" "$ALOG"; then echo "  ok: the hook ran"; else echo "  FAIL: the drop never reached the browser — was the hook set before Tab::show?"; RC=1; fi
if cmp -s "$RUN/dropped.txt" "$UP/dropped.txt"; then echo "  ok: dropped.txt arrived intact in uploads"; else echo "  FAIL: nothing arrived in $UP"; RC=1; fi

if python3 - "$RUN/state/owlery/queue.json" <<'PYTHON'
import json, sys
with open(sys.argv[1]) as source:
    jobs = list(json.load(source)["jobs"].values())
assert [j["host"] for j in jobs] == ["spike-direct"], "the upload used the wrong tab's server"
PYTHON
then echo "  ok: sent to the destination tab's server"; else RC=1; fi
echo "shots: $WORK/shots"
kill $APID $DPID 2>/dev/null; wait 2>/dev/null
exit $RC
