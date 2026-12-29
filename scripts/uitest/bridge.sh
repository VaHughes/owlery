#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# UI owns enable/share/approve/deny/revoke. MCP HTTP supplies agent requests;
# D-Bus only reads status. Token is copied via the real button, never logged.
set -euo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
. "$HERE/preflight.sh"
uitest_preflight "$REPO"
uitest_fresh_build "$REPO"
WORK=$(mktemp -d /tmp/owlery-bridge-ui.XXXXXX)
RUN=$WORK/run
mkdir -p "$RUN/local" "$RUN/config/owlery" "$RUN/state" "$WORK/shots"
UP=$(mktemp -d "$REPO/spike/rig/sandbox/releases/uploads/bridge-ui.XXXXXX")
printf 'approved agent upload\n' > "$RUN/local/source.txt"
python3 - "$RUN" "$UP" <<'PY'
import json,pathlib,sys
run,remote=map(pathlib.Path,sys.argv[1:]);(run/'config/owlery/bookmarks.json').write_text(json.dumps({'items':[{'name':'Bridge UI','host':'spike-direct','local':str(run/'local'),'remote':str(remote)}]}))
PY
DPID= APID= CLIENT=
cleanup(){ [[ -z "$CLIENT" ]] || kill "$CLIENT" 2>/dev/null || true; [[ -z "$APID" ]] || kill "$APID" 2>/dev/null || true; [[ -z "$DPID" ]] || kill "$DPID" 2>/dev/null || true; wait 2>/dev/null || true; rm -rf "$UP"; rm -f "$WORK/token"; }
trap cleanup EXIT
status(){ busctl --user --json=short call io.owlery.Daemon /io/owlery/Daemon io.owlery.Bridge1 Status | python3 -c 'import json,sys; print(json.load(sys.stdin)["data"][0])'; }
await_status(){ local predicate=$1 deadline=$((SECONDS+45));while [[ "$SECONDS" -lt "$deadline" ]];do if status 2>/dev/null | python3 -c "import json,sys;a=json.load(sys.stdin);sys.exit(0 if $predicate else 1)";then return 0;fi;sleep 0.1;done;echo "FAIL: $predicate";status;return 1; }
await_log(){ local deadline=$((SECONDS+30));while [[ "$SECONDS" -lt "$deadline" ]];do grep -Eq -- "$1" "$2" 2>/dev/null && return 0;sleep 0.1;done;cat "$2";return 1; }
geo(){ hyprctl clients -j | python3 -c 'import json,sys;cs=[c for c in json.load(sys.stdin) if c["class"]=="io.owlery.Owlery"];c=next((c for c in cs if c["title"]=="Agent Bridge"),cs[-1]);print("%d,%d %dx%d"%(*c["at"],*c["size"]))'; }
key(){ wtype -M alt -k "$1" -m alt;sleep 0.3; }
HOME=$RUN/local XDG_CONFIG_HOME=$RUN/config XDG_STATE_HOME=$RUN/state OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config "$REPO/target/debug/owlery-daemon" > "$WORK/daemon.log" 2>&1 & DPID=$!
await_log 'listening on' "$WORK/daemon.log"
HOME=$RUN/local XDG_CONFIG_HOME=$RUN/config XDG_STATE_HOME=$RUN/state OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config "$REPO/target/debug/owlery" spike-direct "$UP" > "$WORK/app.log" 2>&1 & APID=$!
await_log 'host key checked' "$WORK/app.log"
sleep 0.5;wtype -k space
await_log 'connected' "$WORK/app.log"
sleep 0.5;wtype -M ctrl -M shift -k a -m shift -m ctrl;sleep 1
hyprctl activewindow -j | python3 -c 'import json,sys;assert json.load(sys.stdin)["title"]=="Agent Bridge"'
await_status 'not a["enabled"]'
grim -g "$(geo)" "$WORK/shots/b0-disabled.png"
key e
await_status 'a["enabled"]'
key c
umask 077
wl-paste --no-newline > "$WORK/token"
python3 - "$WORK/token" <<'PY'
import pathlib,sys
secret=pathlib.Path(sys.argv[1]).read_text();assert len(secret)==64 and all(c in '0123456789abcdef' for c in secret)
PY
key p;wtype 'Bridge UI';key s
await_status 'len(a["grants"])==1'
status > "$WORK/status.json"
grim -g "$(geo)" "$WORK/shots/b1-shared.png"
cat > "$WORK/client.py" <<'PY'
import json,pathlib,sys,urllib.request,urllib.error
root=pathlib.Path(sys.argv[1]);status=json.loads((root/'status.json').read_text());endpoint=status['endpoint'];token=(root/'token').read_text();headers={'Authorization':'Bearer '+token,'Content-Type':'application/json','Accept':'application/json, text/event-stream'}
def call(message):
 request=urllib.request.Request(endpoint,json.dumps(message).encode(),headers,method='POST')
 with urllib.request.urlopen(request,timeout=240) as response:
  data=response.read();return response.headers,json.loads(data) if data else None
if sys.argv[2]=='unauthorized':
 try:urllib.request.urlopen(urllib.request.Request(endpoint,b'{}',{'Content-Type':'application/json'},method='POST'))
 except urllib.error.HTTPError as e:assert e.code==401
 else:raise AssertionError('unauthenticated bridge request succeeded')
 sys.exit(0)
h,_=call({'jsonrpc':'2.0','id':1,'method':'initialize','params':{'protocolVersion':'2025-06-18','capabilities':{},'clientInfo':{'name':'owlery-ui-test','version':'1'}}});headers['Mcp-Session-Id']=h['Mcp-Session-Id'];headers['MCP-Protocol-Version']='2025-06-18'
call({'jsonrpc':'2.0','method':'notifications/initialized'})
command={'op':'list','profile':'Bridge UI','path':''} if sys.argv[2] in ('deny','revoked') else {'op':'copy','profile':'Bridge UI','direction':'upload','local':'source.txt','remote':'approved.txt'}
_,result=call({'jsonrpc':'2.0','id':2,'method':'tools/call','params':{'name':'owlery_command','arguments':{'session':status['grants'][0]['id'],'command':command}}});(root/(sys.argv[2]+'.json')).write_text(json.dumps(result))
PY
python3 "$WORK/client.py" "$WORK" unauthorized
python3 "$WORK/client.py" "$WORK" deny & CLIENT=$!
await_status 'len(a["pending"])==1'
sleep 0.6
grim -g "$(geo)" "$WORK/shots/b2-command-review.png"
key d
wait "$CLIENT";CLIENT=
python3 - "$WORK/deny.json" <<'PY'
import json,sys
assert json.load(open(sys.argv[1]))['result']['isError'] is True
PY
[[ ! -f "$UP/approved.txt" ]]
python3 "$WORK/client.py" "$WORK" approve & CLIENT=$!
await_status 'len(a["pending"])==1'
sleep 0.6;key a
wait "$CLIENT";CLIENT=
python3 - "$WORK/approve.json" <<'PY'
import json,sys
value=json.load(open(sys.argv[1]));assert value['result']['isError'] is False,value
PY
for _ in $(seq 1 300);do [[ -f "$UP/approved.txt" ]] && break;sleep 0.1;done
cmp "$RUN/local/source.txt" "$UP/approved.txt"
for _ in $(seq 1 100); do
    if busctl --user --json=short call io.owlery.Daemon /io/owlery/Daemon io.owlery.Bridge1 Audit u 100 | python3 -c 'import json,sys;a=json.loads(json.load(sys.stdin)["data"][0]);sys.exit(0 if any(e["event"]=="transfer_finished" and ": completed" in e["message"] for e in a) else 1)'; then break; fi
    sleep 0.1
done
busctl --user --json=short call io.owlery.Daemon /io/owlery/Daemon io.owlery.Bridge1 Audit u 100 | python3 -c 'import json,sys;a=json.loads(json.load(sys.stdin)["data"][0]);assert any(e["event"]=="transfer_finished" and ": completed" in e["message"] for e in a)'

await_status 'not a["pending"]'
grim -g "$(geo)" "$WORK/shots/b3-approved.png"
key r
await_status 'not a["grants"]'
python3 "$WORK/client.py" "$WORK" revoked
python3 - "$WORK/revoked.json" <<'PY'
import json,sys
assert json.load(open(sys.argv[1]))['result']['isError'] is True
PY
key l
await_status 'not a["enabled"]'
grim -g "$(geo)" "$WORK/shots/b4-disabled.png"
wtype -k Escape; sleep .4
wtype -M ctrl -M alt -k h -m alt -m ctrl
for _ in $(seq 1 100); do
    if hyprctl activewindow -j | python3 -c 'import json,sys;sys.exit(json.load(sys.stdin).get("title")!="Agent activity")'; then break; fi
    sleep .1
done
hyprctl activewindow -j | python3 -c 'import json,sys;assert json.load(sys.stdin)["title"]=="Agent activity"'
sleep .5
wtype 'approved.txt'; sleep .4
grim -g "$(geo)" "$WORK/shots/b5-agent-activity.png"
printf 'PASS: real UI enables/shares, denies one MCP command, approves an upload, revokes and disables. Screenshots: %s\n' "$WORK/shots"
