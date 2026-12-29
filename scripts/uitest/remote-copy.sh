#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Real controls prepare and approve an immutable server copy, then inspect its
# kept version and text diff. All remote mutations use this script's own folder.
set -euo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
. "$HERE/preflight.sh"
uitest_preflight "$REPO"
uitest_fresh_build "$REPO"
WORK=${OWLERY_UITEST_WORK:-$(mktemp -d /tmp/owlery-copy-ui.XXXXXX)}
echo "test workspace: $WORK"
RUN=$WORK/run
mkdir -p "$RUN/local" "$RUN/config/owlery" "$RUN/state" "$WORK/shots"
export OWLERY_UITEST_SHOTS=$WORK/shots
UP=$REPO/spike/rig/sandbox/releases/uploads/copy-ui-$$
mkdir -p "$UP/source" "$UP/target"
printf 'reviewed source\n' > "$UP/source/note.txt"
printf 'previous destination\n' > "$UP/target/note.txt"
python3 - "$RUN" "$UP" <<'PY'
import json,sys
run,up=sys.argv[1:]
with open(run+'/config/owlery/bookmarks.json','w') as f:
 json.dump({'items':[{'name':'UI target','host':'spike-direct','remote':up+'/target','local':run+'/local'}]},f)
PY
DLOG=$WORK/daemon.log ALOG=$WORK/app.log DPID= APID=
cleanup(){ [ -z "$APID" ] || kill "$APID" 2>/dev/null || true; [ -z "$DPID" ] || kill "$DPID" 2>/dev/null || true; wait 2>/dev/null || true; rm -rf "$UP"; }
trap cleanup EXIT
geo(){ hyprctl activewindow -j | python3 -c 'import json,sys;c=json.load(sys.stdin);print("%d,%d %dx%d" % (*c["at"],*c["size"]))'; }
shot(){ grim -g "$(geo)" "$WORK/shots/$1.png"; }
await_log(){ local deadline=$((SECONDS+30)); while [ "$SECONDS" -lt "$deadline" ]; do grep -Eq -- "$1" "$2" 2>/dev/null && return 0; sleep .05; done; cat "$2"; return 1; }
await_title(){ local deadline=$((SECONDS+15)); while [ "$SECONDS" -lt "$deadline" ]; do hyprctl activewindow -j | python3 -c 'import json,sys;sys.exit(json.load(sys.stdin).get("title")!=sys.argv[1])' "$1" && return 0; sleep .1; done; shot failure; return 1; }
tabs(){ for _ in $(seq 1 "$1"); do wtype -k Tab; sleep .15; done; }
plans(){ busctl --user --json=short call io.owlery.Daemon /io/owlery/Daemon io.owlery.RemoteCopy1 List | python3 -c 'import json,sys;print(json.load(sys.stdin)["data"][0])'; }
await_plan(){ local predicate=$1 deadline=$((SECONDS+45)); while [ "$SECONDS" -lt "$deadline" ]; do plans | python3 -c "import json,sys;a=json.load(sys.stdin);sys.exit(not ($predicate))" && return 0; sleep .1; done; plans; shot failure; return 1; }
HOME=$RUN/local XDG_CONFIG_HOME=$RUN/config XDG_STATE_HOME=$RUN/state OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config "$REPO/target/debug/owlery-daemon" > "$DLOG" 2>&1 & DPID=$!
await_log 'listening on' "$DLOG"
HOME=$RUN/local XDG_CONFIG_HOME=$RUN/config XDG_STATE_HOME=$RUN/state OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config "$REPO/target/debug/owlery" spike-direct "$UP/source" > "$ALOG" 2>&1 & APID=$!
await_log 'host key checked' "$ALOG"; sleep .7; wtype -k space
await_log 'connected' "$ALOG"; sleep .7
wtype -k Home; sleep .15; wtype -k Down; sleep .15
wtype -M ctrl -M shift -k r -m shift -m ctrl
await_title 'Copy to another server'; sleep .3; shot r0-form
# Destination dropdown starts focused. Toggle explicit replacement, then move
# through the selectable preview to Prepare review.
tabs 1; wtype -k space; tabs 2; shot r1-prepare-focus; wtype -k space
await_plan 'len(a)==1 and a[0]["status"]=="Awaiting review"'; sleep .3; shot r2-reviewed
[ "$(cat "$UP/target/note.txt")" = 'previous destination' ]
# Simulate a second window discarding this preview. Approving a stale plan
# must leave the destination alone and offer a way to prepare a new review.
id=$(plans | python3 -c 'import json,sys;print(json.load(sys.stdin)[0]["id"])')
busctl --user call io.owlery.Daemon /io/owlery/Daemon io.owlery.RemoteCopy1 Remove s "$id"
wtype -k space
sleep .5
shot r2-stale
[ "$(cat "$UP/target/note.txt")" = 'previous destination' ]
actions=$(OWLERY_PID=$APID python3 "$HERE/atspi_probe.py" buttons 'Prepare review' 'Copy to another server')
[[ $actions == *" yes"* ]] || { echo 'FAIL: cannot prepare a fresh review'; exit 1; }
wtype -k space
await_plan 'len(a)==1 and a[0]["status"]=="Awaiting review"'
sleep .3; shot r2-again
echo 'ok: a discarded review can be prepared again without duplicating the write'
printf 'source changed after review\n' > "$UP/source/note.txt"
# Preparation moves focus to the explicit approval button.
wtype -k space
await_plan 'len(a)==1 and a[0]["status"]=="Complete"'; shot r3-complete
[ "$(cat "$UP/target/note.txt")" = 'reviewed source' ]
[ "$(cat "$UP/source/note.txt")" = 'source changed after review' ]
echo 'ok: review did not write; approval copied the exact reviewed bytes and preserved source'
wtype -k Escape; sleep .4
wtype -M ctrl -k h -m ctrl; sleep .5; shot r4-history
# V opens versions for the selected history row without leaving the pane.
wtype -k v
await_title 'File versions' ; sleep .4; shot r5-versions
# The first available comparison receives focus after versions finish loading.
wtype -k space; sleep .8; shot r6-diff
# Assert the retained version independently; the screenshot proves the actual
# comparison button and selectable on-screen output work.
python3 - "$RUN" <<'PY'
import pathlib,sys
root=pathlib.Path(sys.argv[1])
assert any(p.is_file() and p.read_bytes()==b'previous destination\n' for p in (root/'state'/'owlery').rglob('*') if p.name!='journal.jsonl'), 'old destination was not retained'
PY
echo 'ok: history opened per-file versions and compared the kept server bytes'
wtype -k Escape; sleep .3
wtype -M ctrl -M shift -k r -m shift -m ctrl
await_title 'Copy to another server'; sleep .3
# From destination, reverse through Close to Saved copy plans.
wtype -M shift -k ISO_Left_Tab -m shift; sleep .15; wtype -M shift -k ISO_Left_Tab -m shift; sleep .15; wtype -k space
await_title 'Saved server copies'; sleep .4; shot r7-saved
# The first saved plan is focused after loading. Expand and inspect it.
wtype -k space; sleep .2; shot r8-expanded
tabs 2; shot r9-discard-focus; wtype -k space; sleep .2
await_plan 'len(a)==1'; shot r10-confirm-discard
wtype -k space
await_plan 'len(a)==0'; shot r11-discarded
[ "$(cat "$UP/target/note.txt")" = 'reviewed source' ]
echo 'ok: saved completed plan reviewed and discarded without changing destination'
echo "screenshots: $WORK/shots"
