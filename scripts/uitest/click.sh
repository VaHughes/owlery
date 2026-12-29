#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# A single click on a host row must select it, not connect to it.
#
# The sheet's own comment promised "double-click or Enter" while GtkListBox's
# default gave it single click, so this is the check that the promise is true.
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

HOME=$RUN XDG_STATE_HOME=$RUN/state OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config \
  "$REPO/target/debug/owlery-daemon" > "$DLOG" 2>&1 &
DPID=$!
for _ in $(seq 1 300); do grep -q "listening on" "$DLOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
HOME=$RUN OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config RUST_LOG=owlery=info \
  "$REPO/target/debug/owlery" > "$ALOG" 2>&1 &
APID=$!
pause 600; settle

ACTIVE=$(hyprctl activewindow -j | python3 -c "import json,sys;print(json.load(sys.stdin).get('class',''))")
[ "$ACTIVE" = "io.owlery.Owlery" ] || { echo "ABORT: focus is on '$ACTIVE'"; kill $APID $DPID; exit 1; }

G=$(geo); XY=${G% *}; WH=${G#* }
X=${XY%,*}; Y=${XY#*,}; W=${WH%x*}
python3 "$HERE/click_once.py" "$(( X + W / 2 ))" "$(( Y + 300 ))" "$G"

pause 500; settle
echo "== did a single click connect?"
if grep -qiE "host key|connected|connecting" "$ALOG"; then
  echo "  FAIL: one click left the sheet"; RC=1
else
  echo "  ok: still on the sheet"; RC=0
fi
kill $APID $DPID 2>/dev/null; wait 2>/dev/null
exit $RC
