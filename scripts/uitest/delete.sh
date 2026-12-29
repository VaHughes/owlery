#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Delete asks first, and the reflex Enter says no.
#
# The safety property this feature stands on cannot be checked without a window:
# it is about where the keyboard focus *lands* when the confirmation opens.
# `files_view` decides the words and `confirm.rs` builds the buttons, but which
# of them holds focus is GTK's answer to a `grab_focus` on `map` — and that call
# does nothing, silently, if the widget is not in a window yet.
#
# **Every negative check here is guarded by a positive one**, and that is not
# ceremony. The first version of this script reported "ok: Enter without reading
# kept the file" on a run where the rig was down: the window never got past the
# host-key error, no pane was ever drawn, and the file was still there because
# nothing whatsoever had happened. A check that passes when the application
# never started is worse than no check, because it is read as evidence. So the
# dialog has to be *seen* on screen before "Enter did not delete" means
# anything.
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
# shellcheck source=preflight.sh
. "$HERE/preflight.sh"
uitest_preflight "$REPO" || exit 1
uitest_fresh_build "$REPO" || exit 1

WORK=${OWLERY_UITEST_WORK:-/tmp/owlery-uitest}
RUN=$WORK/run; rm -rf "$RUN"; mkdir -p "$RUN/state" "$RUN/files" "$WORK/shots"
printf 'THE ONLY COPY\n' > "$RUN/files/precious.txt"
DLOG=$WORK/daemon.log; ALOG=$WORK/app.log; rm -f "$DLOG" "$ALOG"

geo() { hyprctl clients -j | python3 -c "
import json,sys
for c in json.load(sys.stdin):
    if c['class']=='io.owlery.Owlery' and c['title']!='Delete':
        print(f\"{c['at'][0]},{c['at'][1]} {c['size'][0]}x{c['size'][1]}\"); break
"; }
# Is the confirmation on screen? It is an ApplicationWindow titled "Delete",
# which is also why it groups with the app rather than arriving as a stranger.
asking() { hyprctl clients -j | python3 -c "
import json,sys
print(any(c['class']=='io.owlery.Owlery' and c['title']=='Delete' for c in json.load(sys.stdin)))
"; }
settle() { local last="" n=0; for _ in $(seq 1 400); do g=$(geo); [ -z "$g" ] && continue
  if [ "$g" = "$last" ]; then n=$((n+1)); else n=0; last=$g; fi; [ $n -ge 25 ] && break; done; }
pause() { for _ in $(seq 1 ${1:-200}); do hyprctl clients -j >/dev/null 2>&1; done; }

HOME=$RUN XDG_STATE_HOME=$RUN/state XDG_CONFIG_HOME=$RUN/.config \
  OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config \
  "$REPO/target/debug/owlery-daemon" > "$DLOG" 2>&1 &
DPID=$!
trap 'kill ${APID:-} $DPID 2>/dev/null; wait 2>/dev/null' EXIT
for _ in $(seq 1 300); do grep -q "listening on" "$DLOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
grep -q "listening on" "$DLOG" || { echo "ABORT: the daemon never claimed the bus"; tail -5 "$DLOG"; exit 1; }

HOME=$RUN XDG_CONFIG_HOME=$RUN/.config OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config RUST_LOG=owlery=info \
  "$REPO/target/debug/owlery" spike-direct > "$ALOG" 2>&1 &
APID=$!
for _ in $(seq 1 400); do grep -q "host key checked" "$ALOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
grep -q "host key checked" "$ALOG" || {
  echo "ABORT: the host-key screen never appeared. App log:"; tail -5 "$ALOG"; exit 1; }
settle; wtype -k space
for _ in $(seq 1 600); do grep -q "connected" "$ALOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
# Not a soft failure. Everything below drives a pane; without one, every check
# would be measuring an app that is still on the host-key card.
grep -q "connected" "$ALOG" || {
  echo "ABORT: never connected, so there is no pane to test. App log:"; tail -5 "$ALOG"; exit 1; }
pause 400; settle

ACTIVE=$(hyprctl activewindow -j | python3 -c "import json,sys;print(json.load(sys.stdin).get('class',''))")
[ "$ACTIVE" = "io.owlery.Owlery" ] || { echo "ABORT: focus is on '$ACTIVE'"; exit 1; }

RC=0

wtype -k Tab; pause 100                 # into the local pane (it opens at $HOME)
wtype "files"; pause 150                # filter to the staging directory
wtype -k Return; pause 500; settle      # and go into it
wtype "precious"; pause 150             # filter to the one file
wtype -k Down; pause 150                # and select it

# --- the reflex press ------------------------------------------------------
wtype -k Delete; pause 600; settle
grim -g "$(geo)" "$WORK/shots/d1-asked.png"

echo "== does Delete ask before it deletes?"
if [ "$(asking)" = "True" ]; then
  echo "  ok: the confirmation is on screen"
else
  # Without this the next check passes for free, which is exactly how the
  # first version of this script reported success on a run that did nothing.
  echo "  FAIL: no confirmation appeared — nothing below this means anything"
  echo "  status: $(grep -c . "$ALOG") lines in the app log; last: $(tail -1 "$ALOG")"
  exit 1
fi

wtype -k Return; pause 700; settle

echo "== does the confirmation default to not deleting?"
if [ "$(asking)" = "True" ]; then
  echo "  FAIL: Enter did not answer the dialog at all"; RC=1
elif [ -f "$RUN/files/precious.txt" ]; then
  echo "  ok: Enter without reading kept the file"
else
  echo "  FAIL: the reflex Enter deleted it"; RC=1
fi

# --- and now on purpose ----------------------------------------------------
# Alt+D, the mnemonic on the confirming button. Deliberately not "Tab to it and
# press Enter": that asserts a focus order rather than a way in. The mnemonic is
# there because on this dialog the safe answer holds the focus, so confirming
# from the keyboard otherwise means tabbing off it — a step nothing on screen
# suggests.
wtype -k Delete; pause 600; settle
[ "$(asking)" = "True" ] || { echo "  FAIL: the second Delete did not ask"; exit 1; }
wtype -M alt -k d -m alt; pause 900; settle
grim -g "$(geo)" "$WORK/shots/d2-deleted.png"

echo "== did deleting on purpose work?"
if [ -f "$RUN/files/precious.txt" ]; then
  echo "  FAIL: it is still there"; RC=1
else
  echo "  ok: the file is gone"
fi

echo "== was a copy kept, and was it written down?"
KEPT=$(find "$RUN/state/owlery/snapshots" -type f 2>/dev/null | wc -l)
JOURNAL=$RUN/state/owlery/journal.jsonl
if [ "$KEPT" -ge 1 ] && grep -q '"kind":"delete"' "$JOURNAL" 2>/dev/null; then
  echo "  ok: $KEPT kept version(s), and the delete is in the journal"
else
  echo "  FAIL: nothing kept, or nothing journalled"
  echo "  snapshots: $KEPT"
  echo "  journal: $(tail -2 "$JOURNAL" 2>/dev/null || echo '<no journal>')"
  RC=1
fi

exit $RC
