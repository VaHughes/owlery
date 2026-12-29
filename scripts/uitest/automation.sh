#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# A watched sync created through the real form, controlled through its real
# buttons. Bus reads assert state; mutations go through pointer/keyboard UI.
set -euo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
. "$HERE/preflight.sh"
uitest_preflight "$REPO"
uitest_fresh_build "$REPO"
WORK=${OWLERY_UITEST_WORK:-$(mktemp -d /tmp/owlery-automation-ui.XXXXXX)}
echo "test workspace: $WORK"
RUN=$WORK/run
mkdir -p "$RUN/home" "$RUN/local" "$RUN/config" "$RUN/state" "$WORK/shots"
UP=$REPO/spike/rig/sandbox/releases/uploads/automation-ui-$$
mkdir -p "$UP"
printf 'first watched file\n' > "$RUN/local/first.txt"
DLOG=$WORK/daemon.log
ALOG=$WORK/app.log
DPID= APID=
cleanup() {
    [ -z "$APID" ] || kill "$APID" 2>/dev/null || true
    [ -z "$DPID" ] || kill "$DPID" 2>/dev/null || true
    wait 2>/dev/null || true
    rm -rf "$UP"
}
trap cleanup EXIT
pause() { for _ in $(seq 1 "${1:-150}"); do hyprctl clients -j >/dev/null; done; }
# Let focus/layout settle between discrete navigation events, as a person does.
tabs() { for _ in $(seq 1 "$1"); do wtype -k Tab; sleep 0.15; done; }
await_log() {
    local deadline=$((SECONDS + 30))
    while [ "$SECONDS" -lt "$deadline" ]; do
        if grep -Eq -- "$1" "$2" 2>/dev/null; then return 0; fi
        sleep 0.05
    done
    echo "FAIL: missing '$1' in $2"; cat "$2"; return 1
}
geo() {
    hyprctl clients -j | python3 -c '
import json,sys
cs=[c for c in json.load(sys.stdin) if c["class"]=="io.owlery.Owlery"]
if cs:
 c=next((c for c in cs if c.get("title")=="Scheduled and watched sync"),cs[-1])
 print("%d,%d %dx%d" % (*c["at"],*c["size"]))'
}
list_jobs() { busctl --user --json=short call io.owlery.Daemon /io/owlery/Daemon io.owlery.Automation1 List | python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["data"][0])'; }
await_job() {
    local predicate=$1
    local deadline=$((SECONDS + 45))
    while [ "$SECONDS" -lt "$deadline" ]; do
        if list_jobs 2>/dev/null | python3 -c "import json,sys; a=json.load(sys.stdin); sys.exit(0 if $predicate else 1)"; then return 0; fi
        sleep 0.05
    done
    echo "FAIL: saved jobs did not satisfy $predicate"; list_jobs; grim -g "$(geo)" "$WORK/shots/failure.png"; return 1
}
await_file() {
    local deadline=$((SECONDS + 45))
    while [ "$SECONDS" -lt "$deadline" ]; do
        if [ -f "$1" ]; then return 0; fi
        sleep 0.05
    done
    echo "FAIL: $1 never arrived"; cat "$DLOG"; return 1
}
HOME=$RUN/local XDG_CONFIG_HOME=$RUN/config XDG_STATE_HOME=$RUN/state \
    OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config \
    "$REPO/target/debug/owlery-daemon" > "$DLOG" 2>&1 &
DPID=$!
await_log 'listening on' "$DLOG"
HOME=$RUN/local XDG_CONFIG_HOME=$RUN/config XDG_STATE_HOME=$RUN/state \
    OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config \
    "$REPO/target/debug/owlery" spike-direct "$UP" > "$ALOG" 2>&1 &
APID=$!
await_log 'host key checked' "$ALOG"
pause 250
wtype -k space
await_log 'connected' "$ALOG"
pause 250
# The local pane starts at the isolated HOME, which is the folder being watched.
wtype -M ctrl -M shift -k j -m shift -m ctrl
pause 250
hyprctl activewindow -j | python3 -c 'import json,sys; assert json.load(sys.stdin)["title"]=="Scheduled and watched sync"'
grim -g "$(geo)" "$WORK/shots/a0-form.png"
# The form's first entry is Name. Server and roots were copied from the panes.
wtype 'UI watched sync'
sleep 0.2
tabs 4
pause 100
grim -g "$(geo)" "$WORK/shots/a0-watch-focus.png"
wtype -k space
# Watch disables the download control and hides interval; next is debounce,
# then excludes, overwrite authorization, Save.
tabs 4
pause 100
grim -g "$(geo)" "$WORK/shots/a0-save-focus.png"
wtype -k space
await_job "len(a)==1 and a[0]['spec']['trigger']['kind']=='watch'"
await_file "$UP/first.txt"
cmp "$RUN/local/first.txt" "$UP/first.txt"
list_jobs | python3 -c 'import json,sys; a=json.load(sys.stdin)[0]; assert a["spec"]["name"]=="UI watched sync"; assert not a["spec"]["allow_overwrite"]'
grim -g "$(geo)" "$WORK/shots/a1-created.png"
echo 'ok: the form created a watched SFTP sync and its initial file arrived'
wtype -k Escape
printf 'saved after closing the manager\n' > "$RUN/local/later.txt"
await_file "$UP/later.txt"
cmp "$RUN/local/later.txt" "$UP/later.txt"
echo 'ok: watching continues after closing the manager'
# Reopen; Name initially receives focus before the async list populates. Move
# backwards to Remove, Run now, Pause in the preceding saved-job row.
wtype -M ctrl -M shift -k j -m shift -m ctrl
pause 300
hyprctl activewindow -j | python3 -c 'import json,sys; assert json.load(sys.stdin)["title"]=="Scheduled and watched sync"'
# wtype's generated keymap does not translate Tab+Shift into ISO_Left_Tab as
# a hardware keyboard does. GTK's native backwards binding needs both.
for _ in 1 2 3; do
    wtype -M shift -k ISO_Left_Tab -m shift
    sleep 0.15
done
pause 100
grim -g "$(geo)" "$WORK/shots/a1-pause-focus.png"
wtype -k space
await_job "len(a)==1 and not a[0]['enabled']"
printf 'paused file\n' > "$RUN/local/paused.txt"
sleep 4
[ ! -e "$UP/paused.txt" ] || { echo 'FAIL: a paused watcher uploaded a new file'; exit 1; }
grim -g "$(geo)" "$WORK/shots/a2-paused.png"
echo 'ok: Pause is reachable and stops watching'
# Focus is restored to the same job/action across polling redraws.
wtype -k space
await_job "len(a)==1 and a[0]['enabled']"
await_file "$UP/paused.txt"
echo 'ok: Resume keeps keyboard focus and catches changes made while paused'
tabs 2
wtype -k space
await_job 'len(a)==0'
grim -g "$(geo)" "$WORK/shots/a3-removed.png"
echo 'ok: Remove is reachable and retires the saved automation'
echo "shots and logs: $WORK"
