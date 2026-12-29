#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# The bookmark sidebar, driven from the keyboard.
#
# Ctrl+D saves where the window is, navigating updates the saved row, Enter
# opens it again and Delete forgets it. Every one of those touches the file on
# disk, so the script reads it back rather than trusting the screen.
#
# It has found three bugs that no unit test could: a RefCell held across the
# row-activated callback (a panic, not a wrong answer), the selection being
# thrown away by the redraw that opening a bookmark causes, and focus escaping
# a pane to the header's "back to the connect sheet" button.
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
# shellcheck source=preflight.sh
. "$HERE/preflight.sh"
uitest_preflight "$REPO" || exit 1
uitest_fresh_build "$REPO" || exit 1
WORK=${OWLERY_UITEST_WORK:-/tmp/owlery-uitest}
RUN=$WORK/run; rm -rf "$RUN"; mkdir -p "$RUN/state" "$RUN/project" "$WORK/shots"
# `rm -rf "$UP"` and remake it, not `"$UP"/*`: the glob does not match
# dotfiles, so a `.git` left by another script survived every "clean" and
# then shifted every row index in this one. It took a pane full of rows
# nobody put there to notice.
UP=$REPO/spike/rig/sandbox/releases/uploads; rm -rf "${UP:?}"; mkdir -p "$UP"; mkdir -p "$UP/docs"
printf 'x\n' > "$RUN/alpha.txt"; printf 'y\n' > "$RUN/project/inner.txt"
MARKS=$RUN/.config/owlery/bookmarks.json
# The sidebar starts collapsed since 2026-10-04, and Tab skips a collapsed
# sidebar, so every keystroke this script aims at a bookmark row would land in
# a pane instead. Opened in the settings rather than with Ctrl+B: what is under
# test is the rows, and the fold has its own check in the unit tests.
mkdir -p "$RUN/.config/owlery"
printf '{"bookmarks_collapsed": false}\n' > "$RUN/.config/owlery/settings.json"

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

HOME=$RUN XDG_STATE_HOME=$RUN/state OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config \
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
grim -g "$(geo)" "$WORK/shots/b1-empty.png"; echo "1. sidebar before anything is saved"

wtype -k Tab; pause 100                 # into the local pane
wtype -M ctrl -k d -m ctrl; pause 300; settle
grim -g "$(geo)" "$WORK/shots/b2-saved.png"; echo "2. after Ctrl+D"
RC=0
[ -f "$MARKS" ] || { echo "   FAIL: Ctrl+D wrote no file"; RC=1; }
[ -f "$MARKS" ] && python3 -c "
import json;d=json.load(open('$MARKS'))
for b in d['items']: print('   saved:', b['name'], '|', b['host'], '|', b['remote'], '|', b['local'])"

# Navigate the local pane into project/, which the saved row should follow.
wtype -k Down -k Down; pause 100        # onto a row
wtype "project"; pause 150              # filter to the directory
wtype -k Return; pause 400; settle
grim -g "$(geo)" "$WORK/shots/b3-moved.png"; echo "3. after navigating"
python3 -c "
import json;d=json.load(open('$MARKS'))
for b in d['items']: print('   now:  ', b['name'], '|', b['remote'], '|', b['local'])"

# Shift+Tab from the local pane reaches the sidebar; Enter opens the row.
wtype -M shift -k Tab -m shift; pause 200; settle
grim -g "$(geo)" "$WORK/shots/b4-sidebar-focus.png"; echo "4. sidebar focused"
# Enter on the row goes back to the place it saved — the local pane was left
# in project/, so this is a real navigation, not a no-op.
wtype -k Return; pause 500; settle
grim -g "$(geo)" "$WORK/shots/b5-opened.png"; echo "5. after Enter on the bookmark"
sed -e 's/\x1b\[[0-9;]*m//g' "$ALOG" | grep -i "opened\|bookmark" | tail -2 | sed 's/^/   /'

# And Delete forgets it.
wtype -k Delete; pause 400; settle
grim -g "$(geo)" "$WORK/shots/b6-forgotten.png"; echo "6. after Delete"
LEFT=$(python3 -c "
import json;print(len(json.load(open('$MARKS'))['items']))")
echo "   rows left: $LEFT"
# Under the previous focus rule this was 1: opening a bookmark redrew the
# sidebar, the redraw destroyed the focused row, and Delete went nowhere.
[ "$LEFT" = 0 ] || { echo "   FAIL: Delete did not forget the bookmark"; RC=1; }

echo "== app log:"; sed -e 's/\x1b\[[0-9;]*m//g' "$ALOG" | grep -iE "bookmark|error" | tail -4
kill $APID $DPID 2>/dev/null; wait 2>/dev/null
[ "$RC" = 0 ] && echo "== ok" || echo "== FAILED"
exit $RC
