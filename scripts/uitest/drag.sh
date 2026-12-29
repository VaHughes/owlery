#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# Derived, never hardcoded: an absolute path from whoever wrote the script is a
# script that only runs on their machine, and it does not belong in the repository.
REPO=$(cd "$HERE/../.." && pwd)
# shellcheck source=preflight.sh
. "$HERE/preflight.sh"
uitest_preflight "$REPO" || exit 1
uitest_fresh_build "$REPO" || exit 1
WORK=${OWLERY_UITEST_WORK:-/tmp/owlery-uitest}
export OWLERY_UITEST_SHOTS="$WORK/shots"
RUN=$WORK/run; rm -rf "$RUN"; mkdir -p "$RUN/state" "$WORK/shots"
UP=$REPO/spike/rig/sandbox/releases/uploads
# `rm -rf "$UP"` and remake it, not `"$UP"/*`: the glob does not match
# dotfiles, so a `.git` left by another script survived every "clean" and
# then shifted every row index in this one. It took a pane full of rows
# nobody put there to notice.
rm -rf "${UP:?}"; mkdir -p "$UP"
printf 'server side\n' > "$UP/remote-only.txt"
printf 'one\n'   > "$RUN/alpha.txt"
printf 'two\n'   > "$RUN/beta.txt"
printf 'three\n' > "$RUN/gamma.txt"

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
  "$REPO/target/debug/owlery" spike-direct "$UP" > "$ALOG" 2>&1 &
APID=$!
for _ in $(seq 1 400); do grep -q "host key checked" "$ALOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
settle; wtype -k space
for _ in $(seq 1 600); do grep -q "connected" "$ALOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
pause 400; settle

# Another window taking focus mid-test invalidates everything, so refuse to run.
ACTIVE=$(hyprctl activewindow -j | python3 -c "import json,sys;print(json.load(sys.stdin).get('class',''))")
[ "$ACTIVE" = "io.owlery.Owlery" ] || { echo "ABORT: focus is on '$ACTIVE'"; kill $APID $DPID; exit 1; }

G=$(geo); XY=${G% *}; WH=${G#* }
X=${XY%,*}; Y=${XY#*,}; W=${WH%x*}; H=${WH#*x}
# Resolve the actual row. GTK may have created config and state folders
# above it, so a fixed y coordinate can silently transfer the wrong files.
cleanup() { kill "$APID" "$DPID" 2>/dev/null || true; wait 2>/dev/null || true; }
trap cleanup EXIT
row() { OWLERY_PID=$APID python3 "$HERE/atspi_probe.py" row "$1"; }
upload=$(row alpha.txt) || exit 1
read -r sx sy _ <<<"$upload"
echo "-- upload: alpha.txt and beta.txt"
python3 "$HERE/drag_gesture.py" "$((X + sx))" "$((Y + sy))" \
    "$((X + W * 82 / 100))" "$((Y + sy))" "$G" d || exit 1
pause 900; settle
for file in alpha.txt beta.txt; do
    cmp "$RUN/$file" "$UP/$file" || { echo "FAIL: $file was not uploaded intact"; exit 1; }
done
if [ "$(find "$UP" -mindepth 1 -maxdepth 1 | wc -l)" -ne 3 ]; then
    echo "FAIL: extra items were sent"
    exit 1
fi

echo "-- download: remote-only.txt"
download=$(row remote-only.txt) || exit 1
read -r sx sy _ <<<"$download"
python3 "$HERE/drag_gesture.py" "$((X + sx))" "$((Y + sy))" \
    "$((X + W * 45 / 100))" "$((Y + sy))" "$G" u single || exit 1
pause 900; settle
cmp "$UP/remote-only.txt" "$RUN/remote-only.txt" || { echo "FAIL: download differed"; exit 1; }
echo "ok: both selected files uploaded and the remote file downloaded intact"
