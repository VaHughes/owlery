#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Settings opens the schedule; invalid times do not save, valid times persist.
set -euo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
. "$HERE/preflight.sh"
uitest_preflight "$REPO"
uitest_fresh_build "$REPO"
WORK=${OWLERY_UITEST_WORK:-$(mktemp -d /tmp/owlery-bandwidth-ui.XXXXXX)}
echo "test workspace: $WORK"
RUN=$WORK/run
mkdir -p "$RUN/home" "$RUN/config" "$RUN/state" "$WORK/shots"
export OWLERY_UITEST_SHOTS=$WORK/shots
DPID= APID=
cleanup(){ [ -z "$APID" ] || kill "$APID" 2>/dev/null || true; [ -z "$DPID" ] || kill "$DPID" 2>/dev/null || true; wait 2>/dev/null || true; }
trap cleanup EXIT
geo(){ hyprctl activewindow -j | python3 -c 'import json,sys;c=json.load(sys.stdin);print("%d,%d %dx%d" % (*c["at"],*c["size"]))'; }
shot(){ grim -g "$(geo)" "$WORK/shots/$1.png"; }
await_title(){ local deadline=$((SECONDS+20)); while [ "$SECONDS" -lt "$deadline" ]; do hyprctl activewindow -j | python3 -c 'import json,sys;sys.exit(json.load(sys.stdin).get("title")!=sys.argv[1])' "$1" && { uitest_float_owlery; return 0; }; sleep .1; done; shot failure; return 1; }
# Settled after the last Tab as well as between them: typing straight after the
# Tab that lands on the KB/s spin button lost the digits (2026-10-31, GTK 4.24.1),
# and with them the focus count, so Space pressed Cancel instead of Save.
tabs(){ for _ in $(seq 1 "$1"); do wtype -k Tab; sleep .15; done; sleep .3; }
HOME=$RUN/home XDG_CONFIG_HOME=$RUN/config XDG_STATE_HOME=$RUN/state OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config "$REPO/target/debug/owlery-daemon" > "$WORK/daemon.log" 2>&1 & DPID=$!
for _ in $(seq 1 200); do grep -Eq -- 'listening on' "$WORK/daemon.log" && break; sleep .05; done
HOME=$RUN/home XDG_CONFIG_HOME=$RUN/config XDG_STATE_HOME=$RUN/state OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config "$REPO/target/debug/owlery" > "$WORK/app.log" 2>&1 & APID=$!
sleep .8
hyprctl activewindow -j | python3 -c 'import json,sys;assert json.load(sys.stdin)["class"]=="io.owlery.Owlery"'
uitest_float_owlery
read -r AT WH <<<"$(geo)"; X=${AT%,*}; Y=${AT#*,}; H=${WH#*x}
python3 "$HERE/click_once.py" "$((X+62))" "$((Y+H-60))" "$(geo)" b0-settings-click
await_title 'Settings'; sleep .3; shot b1-settings
# The schedule button, found by its label over AT-SPI rather than at an offset
# from the dialog's top. The offset was 662, then 748 when the keyboard-hints
# checkbox joined THE WINDOW, and was wrong again by 2026-10-31, when "Reopen
# last time's tabs" had pushed the button another 100 pixels down and the click
# landed on a footnote. A number measured off a screenshot is right until the
# next row is added above it; a label is right until the button is renamed.
schedule_button(){ OWLERY_PID=$APID python3 "$HERE/atspi_probe.py" buttons 'Bandwidth schedule…' Settings | sed -n 1p; }
read -r AT WH <<<"$(geo)"; X=${AT%,*}; Y=${AT#*,}; read -r BX BY _ <<<"$(schedule_button)"
python3 "$HERE/click_once.py" "$((X+BX))" "$((Y+BY))" "$(geo)" b2-schedule-click
await_title 'Bandwidth schedule'; sleep .2; shot b3-form
CONF=$RUN/config/owlery/settings.json
if [ -f "$CONF" ]; then cp "$CONF" "$WORK/settings-before.json"; fi
# Cancel starts focused. Click the schedule checkbox, then edit its fields.
read -r AT WH <<<"$(geo)"; X=${AT%,*}; Y=${AT#*,}
python3 "$HERE/click_once.py" "$((X+44))" "$((Y+113))" "$(geo)" b4-enabled
tabs 1; wtype -M ctrl -k a -m ctrl; wtype '25:00'
tabs 1; wtype -M ctrl -k a -m ctrl; wtype '06:30'
tabs 1; wtype -M ctrl -k a -m ctrl; wtype '128'
tabs 3; shot b5-save-invalid-focus; wtype -k space
sleep .3; await_title 'Bandwidth schedule'; shot b6-invalid
if [ -f "$WORK/settings-before.json" ]; then cmp "$CONF" "$WORK/settings-before.json"; else [ ! -f "$CONF" ]; fi
echo 'ok: invalid time was refused without changing settings'
# Save wraps to Enabled, then From. Correct just the invalid time.
tabs 2; wtype -M ctrl -k a -m ctrl; wtype '22:15'
tabs 5; wtype -k space
await_title 'Settings'
python3 - "$CONF" <<'PYASSERT'
import json,sys
s=json.load(open(sys.argv[1]))['bandwidth_schedule']
assert s=={'enabled':True,'start_minute':1335,'end_minute':390,'limit_kb':128,'pause_outside':True}, s
PYASSERT
shot b7-saved
# Reopen through Settings and check the persisted form is reachable again.
read -r AT WH <<<"$(geo)"; X=${AT%,*}; Y=${AT#*,}; read -r BX BY _ <<<"$(schedule_button)"
python3 "$HERE/click_once.py" "$((X+BX))" "$((Y+BY))" "$(geo)" b8-reopen-click
await_title 'Bandwidth schedule'; sleep .3; shot b9-reopened
wtype -k Escape; await_title 'Settings'
echo 'ok: valid schedule persisted and reopened through Settings'
echo "screenshots: $WORK/shots"
