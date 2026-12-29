#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# The settings screen: it applies, it saves, and the daemon obeys.
#
# Most assertions read the file back rather than the screen, because the point
# of those settings is what the *other* process does with them.
#
# **The theme is the exception, and it is checked in pixels.** Its whole effect
# is on this window, now; what the file says about it is beside the point. That
# distinction is not academic — "match the desktop" resolved to light on every
# machine for a month while every unit test passed, because the tests covered
# what to do with a preference and nothing covered whether the window followed.
# So Light and Dark are each chosen and the window is measured: the two grounds
# are #faf8f5 and #1a1816, which no threshold can confuse.
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
# shellcheck source=preflight.sh
. "$HERE/preflight.sh"
uitest_preflight "$REPO" || exit 1
uitest_fresh_build "$REPO" || exit 1
WORK=${OWLERY_UITEST_WORK:-/tmp/owlery-uitest}
export OWLERY_UITEST_SHOTS="$WORK/shots"
RUN=$WORK/run; rm -rf "$RUN"; mkdir -p "$RUN/state" "$WORK/shots"
CONF=$RUN/.config/owlery/settings.json
export CONF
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

HOME=$RUN XDG_STATE_HOME=$RUN/state XDG_CONFIG_HOME=$RUN/.config \
  OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config \
  "$REPO/target/debug/owlery-daemon" > "$DLOG" 2>&1 &
DPID=$!
for _ in $(seq 1 300); do grep -q "listening on" "$DLOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
HOME=$RUN XDG_CONFIG_HOME=$RUN/.config OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config RUST_LOG=owlery=info \
  "$REPO/target/debug/owlery" > "$ALOG" 2>&1 &
APID=$!
pause 600; settle
ACTIVE=$(hyprctl activewindow -j | python3 -c "import json,sys;print(json.load(sys.stdin).get('class',''))")
[ "$ACTIVE" = "io.owlery.Owlery" ] || { echo "ABORT: focus is on '$ACTIVE'"; kill $APID $DPID; exit 1; }
RC=0

G=$(geo); XY=${G% *}; WH=${G#* }
X=${XY%,*}; Y=${XY#*,}; H=${WH#*x}
grim -g "$G" "$WORK/shots/s0-sheet.png"
# The Settings button sits at the left of the sheet's footer.
python3 "$HERE/click_once.py" "$(( X + 62 ))" "$(( Y + H - 60 ))" "$G" s1-opened
await_title "Settings" || { echo "ABORT: the settings dialog never appeared"; kill $APID $DPID; exit 1; }
# Mean luminance of a screenshot, 0..255. The dark ground is #1a1816 (~24) and
# the light one #faf8f5 (~248); text and accents move the mean but come nowhere
# near closing a gap that wide.
lum() { python3 -c "
import sys
from PIL import Image, ImageStat
print(round(ImageStat.Stat(Image.open(sys.argv[1]).convert('L')).mean[0]))" "$1"; }

# What the desktop itself is asking for, straight from the portal — the same
# source the application reads, so this cannot agree with a bug in our reading
# of it. 0 no preference and 1 dark both mean dark; 2 means light.
desktop_wants() {
  local n
  n=$(busctl --user call org.freedesktop.portal.Desktop /org/freedesktop/portal/desktop \
        org.freedesktop.portal.Settings Read ss org.freedesktop.appearance color-scheme \
        2>/dev/null | awk '{print $NF}')
  case "$n" in
    2) echo light;;
    "") echo unknown;;
    *) echo dark;;
  esac
}

# Assert the window is the side it was just asked to be.
check_ground() {
  local shot=$1 want=$2 l
  l=$(lum "$shot")
  case $want in
    dark)  if [ "$l" -lt 90 ]; then echo "   ok: the window is dark (luminance $l)";
           else echo "   FAIL: chose Dark and the window is not dark (luminance $l)"; RC=1; fi;;
    light) if [ "$l" -gt 160 ]; then echo "   ok: the window is light (luminance $l)";
           else echo "   FAIL: chose Light and the window is not light (luminance $l)"; RC=1; fi;;
  esac
}

settle
grim -g "$(top)" "$WORK/shots/s2-dialog.png"; echo "1. settings open"

# Offsets read off s2-dialog.png and divided by the 1.25 monitor scale.
D=$(top); DXY=${D% *}; DX=${DXY%,*}; DY=${DXY#*,}
# The three appearance radios, top to bottom: match the desktop, Light, Dark.
python3 "$HERE/click_once.py" "$(( DX + 42 ))" "$(( DY + 129 ))" "$D" s3-dark
pause 400; settle
grim -g "$(top)" "$WORK/shots/s4-dark.png"; echo "2. after choosing Dark"
echo "== did the window actually go dark?"
check_ground "$WORK/shots/s4-dark.png" dark

# And the other way, because a window that is dark whatever you pick would pass
# a one-sided check — which is exactly the shape the light-mode bug had.
python3 "$HERE/click_once.py" "$(( DX + 42 ))" "$(( DY + 101 ))" "$D" s5-light
pause 400; settle
grim -g "$(top)" "$WORK/shots/s6-light.png"; echo "3. after choosing Light"
echo "== and back to light?"
check_ground "$WORK/shots/s6-light.png" light

# **The one that matters.** Explicit Light and Dark were never the broken path:
# "match the desktop" was, for a month, because it watched a GTK property
# nothing sets and so resolved to light on every machine. Checking the two
# explicit choices would have passed throughout. This asks the portal what the
# desktop wants and holds the window to it.
python3 "$HERE/click_once.py" "$(( DX + 42 ))" "$(( DY + 73 ))" "$D" s7-match-desktop
pause 600; settle
grim -g "$(top)" "$WORK/shots/s7-match-desktop.png"
WANT=$(desktop_wants)
echo "== does \"match the desktop\" match the desktop? (portal says $WANT)"
if [ "$WANT" = unknown ]; then
  echo "   SKIP: no appearance portal on this machine to check against"
else
  check_ground "$WORK/shots/s7-match-desktop.png" "$WANT"
fi

# Back to Dark, so the file assertion below still reads what it always did.
python3 "$HERE/click_once.py" "$(( DX + 42 ))" "$(( DY + 129 ))" "$D" s7b-dark-again
pause 400; settle
grim -g "$(top)" "$WORK/shots/s8-dark-again.png"
echo "== and dark again?"
check_ground "$WORK/shots/s8-dark-again.png" dark

# A checkbox, to show that a control on this screen reaches the file the daemon
# reads — and **not** the passwords one it used to be, which is why this is
# worth a paragraph. It was "save a password when I tick remember", 202 into the
# dialog. That control is now well below the fold: the screen has grown a
# section at a time (transfers at once, conflict defaults, the password store,
# editing in place) and since 2026-09-05 its body scrolls, so 202 lands in the
# gap under "THE WINDOW" and clicks nothing at all. The phase then failed on
# every run, on a screen that was working.
#
# "Show only the remote pane" is used instead because it is near the top and
# stays there. The claim being made is the same one — a control here writes the
# file the other process reads — and it is not the setting that matters, it is
# that any of them arrives.
#
# Keyboard traversal below the fold is checked after these pointer phases by
# the real GTK test, which can assert the focused widget's allocated bounds
# against the viewport instead of guessing where its outline is in a screenshot.
python3 "$HERE/click_once.py" "$(( DX + 42 ))" "$(( DY + 231 ))" "$D" s9-single-pane
pause 400; settle

echo "== the file the daemon reads:"
if [ -f "$CONF" ]; then
  python3 -c "
import json;d=json.load(open('$CONF'))
print('   theme          =', d.get('theme'))
print('   single pane    =', d.get('single_pane'))
print('   keep_replaced  =', d.get('keep_replaced_mb'), 'MB')"
  python3 - <<'PYEOF' || RC=1
import json, sys
import os
d = json.load(open(os.environ["CONF"]))
ok = d.get("theme") == "dark" and d.get("single_pane") is True
if not ok:
    print("   FAIL: the clicks did not reach the file", file=sys.stderr)
sys.exit(0 if ok else 1)
PYEOF
else
  echo "   FAIL: nothing was written"; RC=1
fi

kill $APID $DPID 2>/dev/null; wait 2>/dev/null
echo "== keyboard focus follows Tab and Shift+Tab, including below the fold:"
XDG_CONFIG_HOME="$RUN/.config" cargo test --manifest-path "$REPO/Cargo.toml" \
  -p owlery-gtk --lib settings::tests::settings_keyboard_focus_stays_visible \
  -- --ignored --exact --test-threads=1 || RC=1
[ "$RC" = 0 ] && echo "== ok" || echo "== FAILED"
exit $RC
