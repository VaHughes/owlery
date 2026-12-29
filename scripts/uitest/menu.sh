#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# The pane's right-click menu, with a real secondary button.
#
# The menu is the one surface in the window that only a mouse reaches, and until
# this script nothing exercised it: every item calls a function the keys already
# call, and that function is tested, but which items the menu *offers* — and
# what a right-click does to the selection before it offers them — lived in
# `context_menu` and was checked by reading it. Those rules are the menu's whole
# safety story. A right-click into empty space must not put "Delete" over rows
# the pointer is not on; a right-click on a row already in a fifty-file
# selection must not quietly reduce it to one, or "Delete" means something other
# than what the pane showed a moment ago.
#
# What it asserts, and how:
#  - the exact list of items for a file, for empty space, for the `..` row and
#    for a two-row selection — read from the AT-SPI tree, not a screenshot, so a
#    wrong or missing item fails a string comparison;
#  - that a right-click selects an unselected row and leaves a selection it
#    lands inside alone (the rows' SELECTED state, and the menu's own shape:
#    Rename is offered for one row and never for two);
#  - that Escape closes it and the server is byte-for-byte unchanged, and that a
#    left click never opens it;
#  - end to end, with the pointer on the menu items: New folder makes a folder
#    on the server, and Delete asks first, keeps the file on the reflex Enter,
#    and removes it when the dialog's own Delete is clicked.
#
# Clicking a menu item needs to know where the popover is, and a popover is its
# own surface, which AT-SPI reports relative to itself. `atspi_probe.py menu`
# says which of its two ways it used; if the item clicks miss, the dialogs never
# appear and the phase fails saying so — it cannot pass on a miss.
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
UP=$REPO/spike/rig/sandbox/releases/uploads; rm -rf "${UP:?}"; mkdir -p "$UP"
# Names nothing else in either pane has, so a row found by its label is the row
# meant. Directories sort first, so the order is: .., menu-dir, then the files.
mkdir -p "$UP/menu-dir"
for f in menu-alpha menu-beta menu-doomed; do printf '%s\n' "$f" > "$UP/$f.txt"; done
DLOG=$WORK/daemon.log; ALOG=$WORK/app.log; rm -f "$DLOG" "$ALOG"

geo() { hyprctl clients -j | python3 -c "
import json,sys
for c in json.load(sys.stdin):
    if c['class']=='io.owlery.Owlery' and c['title'] not in ('Delete','New folder'):
        print(f\"{c['at'][0]},{c['at'][1]} {c['size'][0]}x{c['size'][1]}\"); break
"; }
dgeo() { hyprctl clients -j | python3 -c "
import json,sys
for c in json.load(sys.stdin):
    if c['class']=='io.owlery.Owlery' and c['title']==sys.argv[1]:
        print(f\"{c['at'][0]},{c['at'][1]} {c['size'][0]}x{c['size'][1]}\"); break
" "$1"; }
title() { hyprctl activewindow -j | python3 -c "
import json,sys
try: print(json.load(sys.stdin).get('title',''))
except Exception: print('')"; }
await_title() { for _ in $(seq 1 400); do [ "$(title)" = "$1" ] && return 0; done; return 1; }
settle() { local last="" n=0; for _ in $(seq 1 400); do g=$(geo); [ -z "$g" ] && continue
  if [ "$g" = "$last" ]; then n=$((n+1)); else n=0; last=$g; fi; [ $n -ge 25 ] && break; done; }
pause() { for _ in $(seq 1 ${1:-200}); do hyprctl clients -j >/dev/null 2>&1; done; }
focused() {
  local a; a=$(hyprctl activewindow -j | python3 -c "import json,sys;print(json.load(sys.stdin).get('class',''))")
  [ "$a" = "io.owlery.Owlery" ] || { echo "ABORT: focus is on '$a', not Owlery — stopping before typing into it"; exit 1; }
}
probe() { OWLERY_PID=$APID python3 "$HERE/atspi_probe.py" "$@"; }
field() { echo "$1" | cut -d' ' -f"$2"; }
# A click at window-relative (x, y) of the main window, or of window $5.
click() {
  local g xy; g=$( [ -n "${5:-}" ] && dgeo "$5" || geo ); xy=${g% *}
  python3 "$HERE/click_once.py" "$(( ${xy%,*} + $1 ))" "$(( ${xy#*,} + $2 ))" "$g" "$3" "${4:-left}" >/dev/null
}
# The server's state, to prove an Escape or a dismissed dialog did nothing.
server() { (cd "$UP" && find . -printf '%p %y %s\n' | sort | md5sum); }
# Right-click window-relative (x, y), wait for the menu, and leave its labels in
# $ITEMS (comma-separated) and its click points in $POINTS.
CX=0; CY=0
open_menu() {
  CX=$1; CY=$2
  click "$1" "$2" "$3" right
  local out=""
  for _ in $(seq 1 15); do out=$(probe menu "$1" "$2") && break; out=""; pause 40; done
  ITEMS=$(echo "$out" | grep -v '^@ ' | paste -sd, -)
  POINTS=$(echo "$out" | grep '^@ ')
  grim -g "$(geo)" "$WORK/shots/$3-menu.png"
  [ -n "$ITEMS" ]
}
point_of() { echo "$POINTS" | awk -F'\t' -v l="@ $1" '$1==l {print $2}'; }
close_menu() {
  focused; wtype -k Escape
  probe menu-gone || { echo "  FAIL: Escape did not close the menu"; RC=1; }
}
expect_items() {   # what, expected (comma-separated)
  if [ "$ITEMS" = "$2" ]; then echo "  ok: $1 offers: $ITEMS"
  else echo "  FAIL: $1 offers: '$ITEMS'"; echo "        expected:   '$2'"; RC=1; fi
}
row() { probe row "$1" || { echo "  FAIL: no row '$1' on screen"; exit 1; }; }
selected() { probe rows "$1" | awk -F'\t' '$2=="yes"{print $1}' | paste -sd, -; }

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

G=$(geo); WH=${G#* }
read -r RX RY RW RH < <(probe root) || { echo "ABORT: the window is not on the AT-SPI bus"; exit 1; }
if [ "$RX" -ne 0 ] || [ "$RY" -ne 0 ] || [ $(( RW - ${WH%x*} )) -gt 4 ] || [ $(( ${WH%x*} - RW )) -gt 4 ] \
   || [ $(( RH - ${WH#*x} )) -gt 4 ] || [ $(( ${WH#*x} - RH )) -gt 4 ]; then
  echo "ABORT: AT-SPI says the window is $RX,$RY ${RW}x$RH; the compositor says $WH."
  exit 1
fi
# A menu already open would be read as the one this script opens.
if probe menu >/dev/null 2>&1; then echo "ABORT: a context menu is open before anything was clicked"; exit 1; fi

RC=0
FILE_ITEMS="Copy to the other pane,Move to the other pane,Rename,Edit here,Delete,New folder,Go to folder,Properties"
FOLDER_ITEMS="New folder,Go to folder"
TWO_ITEMS="Copy to the other pane,Move to the other pane,Delete,New folder,Go to folder,Properties"
BASE=$(server)

echo "== a left click selects and never opens the menu"
A=$(row menu-alpha.txt)
click "$(field "$A" 1)" "$(field "$A" 2)" m1-left
pause 200
if probe menu >/dev/null 2>&1; then echo "  FAIL: a left click opened the menu"; RC=1; close_menu
else echo "  ok: no menu"; fi
[ "$(selected menu-alpha.txt)" = "menu-alpha.txt" ] && echo "  ok: and menu-alpha.txt is selected" \
  || { echo "  FAIL: selection after the left click is '$(selected menu-alpha.txt)'"; RC=1; }

echo "== right-click a file: every file action, and it is selected"
B=$(row menu-beta.txt)
if open_menu "$(field "$B" 1)" "$(field "$B" 2)" m2-file; then
  expect_items "a file row" "$FILE_ITEMS"
  [ "$(selected menu-beta.txt)" = "menu-beta.txt" ] && echo "  ok: the row under the pointer became the selection" \
    || { echo "  FAIL: selection is '$(selected menu-beta.txt)', expected menu-beta.txt alone"; RC=1; }
  close_menu
else echo "  FAIL: no menu appeared on a right-click on a file row"; exit 1; fi
[ "$(server)" = "$BASE" ] && echo "  ok: Escape left the server untouched" || { echo "  FAIL: the server changed"; RC=1; }

echo "== right-click the empty space below the rows: the folder's actions only"
read -r EX EY < <(probe below menu-alpha.txt) || { echo "  FAIL: no empty space below the rows"; exit 1; }
if open_menu "$EX" "$EY" m3-empty; then expect_items "empty space with a file selected" "$FOLDER_ITEMS"; close_menu
else echo "  FAIL: no menu on empty space"; RC=1; fi

# The same, with a *directory* selected. The rule in `context_menu` is that a
# click on nothing is about the folder and nothing else; "Measure size" is the
# one item whose condition does not also ask whether a row was aimed at.
D=$(row menu-dir)
click "$(field "$D" 1)" "$(field "$D" 2)" m4-dir-picked
if open_menu "$EX" "$EY" m4-empty-dir; then expect_items "empty space with a folder selected" "$FOLDER_ITEMS"; close_menu
else echo "  FAIL: no menu on empty space"; RC=1; fi

echo "== right-click the .. row: navigation, so the folder's actions only"
P=$(row ..)
if open_menu "$(field "$P" 1)" "$(field "$P" 2)" m5-parent; then
  expect_items "the .. row" "$FOLDER_ITEMS"; close_menu
else echo "  FAIL: no menu on the .. row"; RC=1; fi

echo "== inside a two-row selection a right-click keeps both; outside it, it picks one"
A=$(row menu-alpha.txt)
click "$(field "$A" 1)" "$(field "$A" 2)" m6-alpha
focused; wtype -M shift -k Down -m shift; pause 300
SEL=$(selected menu-alpha.txt)
if [ "$SEL" != "menu-alpha.txt,menu-beta.txt" ]; then
  echo "  FAIL: Shift+Down should have selected alpha and beta, selection is '$SEL' — cannot test this"; RC=1
else
  B=$(row menu-beta.txt)
  if open_menu "$(field "$B" 1)" "$(field "$B" 2)" m7-inside; then
    expect_items "a row inside a two-row selection" "$TWO_ITEMS"
    [ "$(selected menu-alpha.txt)" = "menu-alpha.txt,menu-beta.txt" ] && echo "  ok: both rows still selected" \
      || { echo "  FAIL: the right-click changed the selection to '$(selected menu-alpha.txt)'"; RC=1; }
    close_menu
  else echo "  FAIL: no menu"; RC=1; fi
  X=$(row menu-doomed.txt)
  if open_menu "$(field "$X" 1)" "$(field "$X" 2)" m8-outside; then
    expect_items "a row outside the selection" "$FILE_ITEMS"
    [ "$(selected menu-alpha.txt)" = "menu-doomed.txt" ] && echo "  ok: the selection became the row aimed at" \
      || { echo "  FAIL: selection is '$(selected menu-alpha.txt)'"; RC=1; }
    close_menu
  else echo "  FAIL: no menu"; RC=1; fi
fi
[ "$(server)" = "$BASE" ] && echo "  ok: none of that touched the server" || { echo "  FAIL: the server changed"; RC=1; }

echo "== New folder, from the menu, with the pointer"
if open_menu "$EX" "$EY" m9-new; then
  PT=$(point_of "New folder")
  [ -n "$PT" ] || { echo "  FAIL: no point for 'New folder' in: $POINTS"; exit 1; }
  click "${PT% *}" "${PT#* }" m10-new-clicked
  if await_title "New folder"; then
    focused; wtype "menu-made"; pause 200; focused; wtype -k Return
    for _ in $(seq 1 300); do [ -d "$UP/menu-made" ] && break; pause 10; done
    [ -d "$UP/menu-made" ] && echo "  ok: menu-made exists on the server" || { echo "  FAIL: no folder on the server"; RC=1; }
  else
    echo "  FAIL: clicking the item at $PT opened no 'New folder' dialog (missed the popover?)"; RC=1
    probe menu >/dev/null 2>&1 && close_menu
  fi
else echo "  FAIL: no menu"; RC=1; fi
pause 300; settle

echo "== Delete, from the menu: asks, keeps it on the reflex Enter, removes it on purpose"
delete_from_menu() {
  local X; X=$(row menu-doomed.txt)
  open_menu "$(field "$X" 1)" "$(field "$X" 2)" "$1" || { echo "  FAIL: no menu"; return 1; }
  local PT; PT=$(point_of "Delete")
  [ -n "$PT" ] || { echo "  FAIL: no point for 'Delete' in: $POINTS"; return 1; }
  click "${PT% *}" "${PT#* }" "$1-clicked"
  await_title "Delete" || { echo "  FAIL: clicking Delete at $PT asked nothing (missed the popover?)"; return 1; }
}
if delete_from_menu m11-delete; then
  echo "  ok: the confirmation is on screen"
  focused; wtype -k Return; pause 700; settle
  if [ "$(title)" = "Delete" ]; then echo "  FAIL: Enter did not answer the dialog"; RC=1
  elif [ -f "$UP/menu-doomed.txt" ]; then echo "  ok: the reflex Enter kept the file"
  else echo "  FAIL: the reflex Enter deleted it"; RC=1; fi
  if delete_from_menu m12-delete-again; then
    BTN=$(probe buttons Delete Delete | sed -n 1p)
    if [ -z "$BTN" ]; then echo "  FAIL: no Delete button in the dialog"; RC=1
    else
      click "$(field "$BTN" 1)" "$(field "$BTN" 2)" m13-confirmed left Delete
      for _ in $(seq 1 300); do [ -f "$UP/menu-doomed.txt" ] || break; pause 10; done
      [ -f "$UP/menu-doomed.txt" ] && { echo "  FAIL: still on the server after confirming"; RC=1; } \
        || echo "  ok: gone from the server"
    fi
  else RC=1; fi
else RC=1; fi
grim -g "$(geo)" "$WORK/shots/m14-end.png"

echo
echo "shots in $WORK/shots (m1–m14)"
exit $RC
