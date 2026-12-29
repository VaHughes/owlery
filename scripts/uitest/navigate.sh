#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# The pane header and its navigation.
#
# Every string here is decided in `path_bar`, `compare` and `sync_browse` and
# unit-tested there. What no test without a display can settle is whether a
# header that gained a crumb bar, two menu buttons and a tag column still fits
# on one line — the queue panel's speed reading wrapped for exactly that reason
# and every test passed while it did.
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
# A deep local tree, so the crumb bar has something to fold.
mkdir -p "$RUN/var/www/example.com/releases/2026/september/assets"
printf 'shared\n' > "$RUN/var/www/example.com/releases/2026/september/assets/app.js"
# `rm -rf "$UP"` and remake it, not `"$UP"/*`: the glob does not match
# dotfiles, so a `.git` left by another script survived every "clean" and
# then shifted every row index in this one. It took a pane full of rows
# nobody put there to notice.
UP=$REPO/spike/rig/sandbox/releases/uploads; rm -rf "${UP:?}"; mkdir -p "$UP"
# One name in common with the local side and one only on the server, so the
# comparison has both a match and a difference to mark.
printf 'different\n' > "$UP/app.js"
printf 'remote only\n' > "$UP/server.log"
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

grim -g "$(geo)" "$WORK/shots/n1-headers.png"; echo "1. both pane headers at their starting paths"

# Walk the local pane deep enough that the crumb bar has to fold.
wtype -k Tab; pause 100
for seg in var www example.com releases 2026 september assets; do
  wtype "$seg"; pause 120; wtype -k Return; pause 400
done
settle
grim -g "$(geo)" "$WORK/shots/n2-deep-crumbs.png"; echo "2. a deep path — the crumb bar folds the middle"

# Ctrl+G, with something typed in it.
wtype -M ctrl -k g -m ctrl; pause 500; settle
wtype "~"; pause 200
grim -g "$(geo)" "$WORK/shots/n3-goto.png"; echo "3. go to folder (Ctrl+G)"
wtype -k Escape; pause 300; settle

echo
echo "shots in $WORK/shots"
echo "  n1  both headers — crumbs, history and go-to buttons on one line"
echo "  n2  a deep path, folded in the middle"
echo "  n3  the go-to-folder box"
kill $APID $DPID 2>/dev/null; wait 2>/dev/null
rm -f "$UP"/*
