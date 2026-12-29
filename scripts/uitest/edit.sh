#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Ctrl+E on a file in the remote pane opens it, and saving sends it back.
#
# What a save *means* is decided in `owlery_daemon::edit` and proved against the
# real rig by `tests/e2e.rs` — including the refusal to overwrite a copy that
# moved underneath. None of that needs a window. What only a window can answer
# is the half that lives here:
#
#   * that Ctrl+E reaches the pane at all, in the remote pane and not the local
#     one, and says something when it is pressed on a folder;
#   * that the editor is launched **once**, and only once the file is really on
#     disk — the daemon re-sends the whole session list on every change, so a
#     window without `editors_opened` would launch a fresh editor every second
#     for as long as the file stayed open;
#   * that the status line says the save went, which is the only feedback the
#     feature has.
#
# The "editor" here is a script that records that it was run and what it was
# given, because a real editor would need a human to type in it. It is named in
# the settings file the app reads, which is the same route a user takes.
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
# shellcheck source=preflight.sh
. "$HERE/preflight.sh"
uitest_preflight "$REPO" || exit 1
uitest_fresh_build "$REPO" || exit 1
WORK=${OWLERY_UITEST_WORK:-/tmp/owlery-uitest}
RUN=$WORK/run; rm -rf "$RUN"; mkdir -p "$RUN/state" "$RUN/.config/owlery" "$WORK/shots"
# `rm -rf "$UP"` and remake it, not `"$UP"/*`: the glob does not match
# dotfiles, so a `.git` left by another script survived every "clean" and
# then shifted every row index in this one. It took a pane full of rows
# nobody put there to notice.
UP=$REPO/spike/rig/sandbox/releases/uploads; rm -rf "${UP:?}"; mkdir -p "$UP"
DLOG=$WORK/daemon.log; ALOG=$WORK/app.log; rm -f "$DLOG" "$ALOG"

# The file to edit, in `uploads/` and never the sandbox root — a rig test next
# door asserts the root's contents exactly, on purpose.
printf 'listen 80;\n' > "$UP/site.conf"

# The stand-in editor. Records the path it was handed and then edits the file,
# which is what a person would do; the daemon's watcher does the rest.
FAKE=$WORK/fake-editor.sh
EDITED=$WORK/editor-ran
rm -f "$EDITED" "$EDITED.contents"
# The log path is baked in rather than read from the environment: the app
# spawns this, and a test that depended on our variable surviving that hop
# would be testing the wrong thing.
cat > "$FAKE" <<EDITOR
#!/usr/bin/env bash
echo "\$1" >> "$EDITED"
cat "\$1" >> "$EDITED.contents"
[ "\$(wc -l < "$EDITED")" -eq 1 ] || exit 0
printf 'listen 8080;\\n' > "\$1"
EDITOR
chmod +x "$FAKE"

# Named in the settings file, the same route a user takes through Settings.
cat > "$RUN/.config/owlery/settings.json" <<JSON
{"theme":"system","save_passwords":true,"keep_replaced_mb":64,
 "editor":"$FAKE %f"}
JSON

geo() { hyprctl clients -j | python3 -c "
import json,sys
for c in json.load(sys.stdin):
    if c['class']=='io.owlery.Owlery':
        print(f\"{c['at'][0]},{c['at'][1]} {c['size'][0]}x{c['size'][1]}\"); break
"; }
settle() { local last="" n=0; for _ in $(seq 1 400); do g=$(geo); [ -z "$g" ] && continue
  if [ "$g" = "$last" ]; then n=$((n+1)); else n=0; last=$g; fi; [ $n -ge 25 ] && break; done; }
pause() { for _ in $(seq 1 ${1:-200}); do hyprctl clients -j >/dev/null 2>&1; done; }
await() { local n=$1 pat=$2 f=${3:-$ALOG}; for _ in $(seq 1 900); do
  [ "$(grep -c "$pat" "$f" 2>/dev/null)" -ge "$n" ] && return 0; hyprctl clients -j >/dev/null 2>&1; done; return 1; }

HOME=$RUN XDG_STATE_HOME=$RUN/state XDG_CONFIG_HOME=$RUN/.config \
  OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config \
  "$REPO/target/debug/owlery-daemon" > "$DLOG" 2>&1 &
DPID=$!
for _ in $(seq 1 300); do grep -q "listening on" "$DLOG" 2>/dev/null && break; hyprctl clients -j >/dev/null 2>&1; done
HOME=$RUN XDG_CONFIG_HOME=$RUN/.config XDG_STATE_HOME=$RUN/state \
  OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config RUST_LOG=owlery=info \
  "$REPO/target/debug/owlery" spike-direct "$UP" > "$ALOG" 2>&1 &
APID=$!
await 1 "host key checked" || { echo "ABORT: no host-key verdict"; kill $APID $DPID; exit 1; }
settle; wtype -k space
await 1 "connected" || { echo "ABORT: never connected"; kill $APID $DPID; exit 1; }
pause 400; settle

ACTIVE=$(hyprctl activewindow -j | python3 -c "import json,sys;print(json.load(sys.stdin).get('class',''))")
[ "$ACTIVE" = "io.owlery.Owlery" ] || { echo "ABORT: focus is on '$ACTIVE'"; kill $APID $DPID; exit 1; }
RC=0

# **The keyboard lands in the REMOTE pane on connect**, not the local one, and
# the first version of this script assumed the opposite — so it drove the whole
# sequence one pane out of step and reported the feature broken when it was
# working. Nothing here should assume; the phases below say which pane they are
# in and get there deliberately.
#
# The other thing that first version got wrong is worth keeping in mind: its
# opening check grepped the *log* for a sentence that only ever reaches the
# status line, so it passed whenever nothing at all had happened. That is the
# exact failure `preflight.sh` exists to stop, one level up. Refusals are logged
# now, so these checks can tell "it refused" from "it did nothing".

echo "== Ctrl+E with nothing picked says so"
# Focus is in the remote pane, on `..`, which is navigation rather than a file.
wtype -M ctrl -k e -m ctrl
await 1 "edit refused" || { echo "  FAIL: Ctrl+E never reached the pane"; RC=1; }
if grep -q "Pick a file to edit" "$ALOG"; then
  echo "  ok: it said which refusal it was"
else
  echo "  FAIL: refused for the wrong reason: $(grep -a 'edit refused' "$ALOG" | tail -1)"; RC=1
fi

echo "== Ctrl+E in the local pane refuses, and says why"
# Tab from the remote pane reaches the local one — the cycle is local, remote,
# queue, and the queue is not a stop while it is empty.
wtype -k Tab; pause 300
wtype -k Down; pause 200
wtype -M ctrl -k e -m ctrl
await 2 "edit refused" || { echo "  FAIL: Ctrl+E did nothing in the local pane"; RC=1; }
if grep -q "Editing in place is for files on the server" "$ALOG"; then
  echo "  ok: the local pane is refused with a sentence, not silence"
else
  echo "  FAIL: wrong refusal in the local pane"; RC=1
fi
if grep -q "asked the daemon to open" "$ALOG"; then
  echo "  FAIL: the local pane started an edit session"; RC=1
fi

echo "== back to the remote pane, pick site.conf, Ctrl+E"
wtype -k Tab; pause 300
# The remote pane lists `uploads/`: "..", then site.conf. One Down from the top
# lands on the file, and the arrow selects rather than only moving the cursor.
wtype -k Down; pause 200
grim -g "$(geo)" "$WORK/shots/e0-selected.png"
wtype -M ctrl -k e -m ctrl
await 1 "asked the daemon to open a file for editing" || {
  echo "  FAIL: Ctrl+E never started a session"; RC=1; }

echo "== the editor is launched, once, and only once the file is really there"
for _ in $(seq 1 900); do [ -s "$EDITED" ] && break; hyprctl clients -j >/dev/null 2>&1; done
if [ -s "$EDITED" ]; then
  echo "  ok: the editor ran on $(head -1 "$EDITED")"
else
  echo "  FAIL: the editor was never launched"; RC=1
fi
# The working copy must have had the server's bytes in it when the editor
# opened. An editor pointed at a file mid-download fires its own "changed on
# disk" prompt within the second, which is why `begin` does not launch one.
FIRST=$(head -1 "$EDITED" 2>/dev/null)
if [ -n "$FIRST" ] && [ "$(basename "$FIRST")" = "site.conf" ]; then
  echo "  ok: the working copy keeps the file's own name"
else
  echo "  FAIL: the editor was handed '$FIRST'"; RC=1
fi

echo "== the edit went back to the server on its own"
for _ in $(seq 1 900); do grep -q "listen 8080" "$UP/site.conf" 2>/dev/null && break
  hyprctl clients -j >/dev/null 2>&1; done
if grep -q "listen 8080" "$UP/site.conf"; then
  echo "  ok: the server has the edit"
else
  echo "  FAIL: the server still has: $(cat "$UP/site.conf")"; RC=1
fi
grim -g "$(geo)" "$WORK/shots/e1-saved.png"

echo "== and the editor was launched once, not once per signal"
# The daemon re-sends the whole list on every change and a session sits in
# `ready` for as long as somebody has it open, so a window without
# `editors_opened` launches a fresh editor every second. Give it several
# seconds' worth of ticks and count.
pause 1200
N=$(wc -l < "$EDITED")
if [ "$N" -eq 1 ]; then
  echo "  ok: one editor for one session"
else
  echo "  FAIL: the editor was launched $N times"; RC=1
fi

echo "== the status line says the save went"
grim -g "$(geo)" "$WORK/shots/e2-status.png"
echo "  (read $WORK/shots/e2-status.png: the bar should say \"sent back once\")"

echo "== an idle server change offers recovery before a local save"
printf 'listen 9090;\n' > "$UP/site.conf"
IDLE_DEADLINE=$((SECONDS + 40))
IDLE_NOTICED=false
while [ "$SECONDS" -lt "$IDLE_DEADLINE" ]; do
  if busctl --user --json=short call io.owlery.Daemon /io/owlery/Daemon io.owlery.Edit1 List | grep -q '"stale"'; then
    IDLE_NOTICED=true
    break
  fi
  hyprctl clients -j >/dev/null 2>&1
done
if "$IDLE_NOTICED" && grep -q 'listen 8080' "$FIRST"; then
  echo "  ok: the idle change was noticed and the editor's copy stayed intact"
else
  echo "  FAIL: idle detection did not preserve the clean editor copy"; RC=1
fi
# An external editor may write its previously unsaved buffer after the check.
printf 'my unsent changes\n' > "$FIRST"
grim -g "$(geo)" "$WORK/shots/e3-idle-conflict.png"
wtype -M ctrl -M alt -k e -m alt -m ctrl
await 1 "asked to open the server version" || { echo "  FAIL: Ctrl+Alt+E did not request recovery"; RC=1; }
for _ in $(seq 1 900); do
  [ "$(wc -l < "$EDITED")" -ge 2 ] && break
  hyprctl clients -j >/dev/null 2>&1
done
SECOND=$(sed -n '2p' "$EDITED")
if [ -n "$SECOND" ] && [ "$SECOND" != "$FIRST" ] && grep -q 'listen 9090' "$SECOND" && grep -q 'listen 9090' "$EDITED.contents"; then
  echo "  ok: a new editor opened the complete server version"
else
  echo "  FAIL: the new server version was not opened"; RC=1
fi
if grep -q 'my unsent changes' "$FIRST"; then
  echo "  ok: the old editor's work was kept at $FIRST"
else
  echo "  FAIL: the old working copy was lost"; RC=1
fi
printf 'late save in the old editor\n' > "$FIRST"
if [ -n "$SECOND" ]; then printf 'listen 9443;\n' > "$SECOND"; fi
for _ in $(seq 1 900); do
  grep -q 'listen 9443' "$UP/site.conf" && break
  hyprctl clients -j >/dev/null 2>&1
done
if grep -q 'listen 9443' "$UP/site.conf"; then
  echo "  ok: saving the new copy sends it back"
else
  echo "  FAIL: the new working copy did not reach the server"; RC=1
fi
pause 500
[ "$(wc -l < "$EDITED")" -eq 2 ] || { echo "  FAIL: recovery launched more than one editor"; RC=1; }
grim -g "$(geo)" "$WORK/shots/e3-recovered.png"

echo "== Ctrl+Shift+E ends the session and removes the working copy"
# Driven from the keyboard, and that is not merely convenient: the bar's button
# was the *only* way to end a session until this run, which in a keyboard-first
# program is a hole. It was found here, by a script that could not reach the
# button — the bar sits above the transfers panel, so its distance from the
# bottom of the window depends on how many queue rows there are, and every
# fixed offset was going to be wrong on the day a test queued one more job.
STATE=$RUN/state/owlery/edit
BEFORE=$(find "$STATE" -mindepth 1 -maxdepth 1 -type d 2>/dev/null | wc -l)
[ "$BEFORE" -ge 1 ] || { echo "  FAIL: no working copy under $STATE"; RC=1; }
wtype -M ctrl -M shift -k e -m shift -m ctrl
await 1 "stopped editing" || { echo "  FAIL: Ctrl+Shift+E did nothing"; RC=1; }
for _ in $(seq 1 600); do
  AFTER=$(find "$STATE" -mindepth 1 -maxdepth 1 -type d 2>/dev/null | wc -l)
  [ "$AFTER" -lt "$BEFORE" ] && break
  hyprctl clients -j >/dev/null 2>&1
done
AFTER=$(find "$STATE" -mindepth 1 -maxdepth 1 -type d 2>/dev/null | wc -l)
if [ "$AFTER" -lt "$BEFORE" ]; then
  echo "  ok: the session ended and its new working copy went with it"
  grep -q "late save in the old editor" "$FIRST" || { echo "  FAIL: stopping deleted the earlier edits"; RC=1; }
else
  echo "  FAIL: $BEFORE working copies before, $AFTER after"; RC=1
fi
pause 300
grim -g "$(geo)" "$WORK/shots/e4-after-stop.png"
echo "  (read $WORK/shots/e4-after-stop.png: the bar should be gone)"

echo "shots: $WORK/shots"
kill $APID $DPID 2>/dev/null; wait 2>/dev/null
exit $RC
