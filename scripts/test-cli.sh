#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Real binaries on a private session bus; safe to run beside desktop tests.
set -euo pipefail
# The checks below read log fields. ANSI colors would split them.
export NO_COLOR=1
REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
    # An ordinary session bus can auto-start the packaged daemon with the
    # desktop user's real state while the test daemon is restarting.
    bus_dir=$(mktemp -d /tmp/owlery-cli-bus.XXXXXX)
    trap 'rm -rf "$bus_dir"' EXIT
    cat > "$bus_dir/bus.conf" <<EOF
<busconfig>
  <type>session</type>
  <listen>unix:dir=$bus_dir</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow own="*"/>
    <allow send_destination="*"/>
    <allow receive_sender="*"/>
  </policy>
</busconfig>
EOF
    dbus-run-session --config-file="$bus_dir/bus.conf" -- bash -euo pipefail -c 'source "$1"; run_cli_test' bash "$REPO/scripts/test-cli.sh"
    exit
fi

run_cli_test() (
WORK=$(mktemp -d /tmp/owlery-cli-test.XXXXXX)
REMOTE=$(mktemp -d "$REPO/spike/rig/sandbox/releases/uploads/cli-test.XXXXXX")
DPID=
cleanup() { [[ -z "$DPID" ]] || kill "$DPID" 2>/dev/null || true; wait 2>/dev/null || true; rm -rf "$REMOTE"; }
trap cleanup EXIT
mkdir -p "$WORK/home" "$WORK/config/owlery" "$WORK/state" "$WORK/local" "$REMOTE/destination"
export HOME=$WORK/home XDG_CONFIG_HOME=$WORK/config XDG_STATE_HOME=$WORK/state OWLERY_SSH_CONFIG=$REPO/spike/rig/ssh_config
python3 - "$WORK" "$REMOTE" <<'PY'
import json,sys,pathlib
work,remote=map(pathlib.Path,sys.argv[1:])
(work/'config/owlery/bookmarks.json').write_text(json.dumps({'items':[
 {'name':'CLI test','host':'spike-direct','local':str(work/'local'),'remote':str(remote)},
 {'name':'CLI destination','host':'spike-direct','local':str(work/'local'),'remote':str(remote/'destination')},
]}))
PY
start_daemon() {
    OWLERY_LOG=debug "$REPO/target/debug/owlery-daemon" >> "${1:-$WORK/daemon.log}" 2>&1 & DPID=$!
    for _ in $(seq 1 200); do
        kill -0 "$DPID" || return 1
        if [[ $(busctl --user call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus GetConnectionUnixProcessID s io.owlery.Daemon 2>/dev/null) == "u $DPID" ]]; then return; fi
        sleep 0.05
    done
    echo "FAIL: daemon did not start; see $WORK/daemon.log" >&2
    return 1
}
start_daemon
CLI=$REPO/target/debug/owlery-cli
"$CLI" profiles > "$WORK/profiles.log"
grep -Eq -- 'CLI test' "$WORK/profiles.log"
printf 'first local bytes\n' > "$WORK/local/source"
printf 'server original\n' > "$REMOTE/server"
"$CLI" ls 'CLI test' > "$WORK/listing.log"
grep -Eq -- 'server' "$WORK/listing.log"
"$CLI" sync 'CLI test' --dry-run --mirror > "$WORK/dry-run.log"
[[ -f "$REMOTE/server" && ! -f "$REMOTE/source" ]]
if "$CLI" cp 'CLI test' source uploaded < /dev/null > "$WORK/unapproved.log" 2>&1; then echo 'FAIL: unapproved CLI command succeeded'; exit 1; fi
[[ ! -f "$REMOTE/uploaded" ]]
if "$CLI" cp 'CLI test' source uploaded --dry-run --yes > "$WORK/unsupported-dry-run.log" 2>&1; then echo 'FAIL: cp accepted an unsupported dry run'; exit 1; fi
[[ ! -f "$REMOTE/uploaded" ]]
if "$CLI" rm 'CLI test' server --dry-run --yes > "$WORK/unsupported-delete-dry-run.log" 2>&1; then echo 'FAIL: rm accepted an unsupported dry run'; exit 1; fi
[[ $(cat "$REMOTE/server") == 'server original' ]]
"$CLI" cp 'CLI test' source uploaded --yes
cmp "$WORK/local/source" "$REMOTE/uploaded"
printf 'changed source\n' > "$WORK/local/source"
if "$CLI" cp 'CLI test' source uploaded --yes > "$WORK/unapproved-replace.log" 2>&1; then echo 'FAIL: replacement without --replace succeeded'; exit 1; fi
"$CLI" cp 'CLI test' source uploaded --replace --yes
cmp "$WORK/local/source" "$REMOTE/uploaded"
"$CLI" mv 'CLI test' downloaded server --download --yes
[[ ! -f "$REMOTE/server" ]]
[[ $(cat "$WORK/local/downloaded") == 'server original' ]]
"$CLI" remote-copy 'CLI test' 'CLI destination' uploaded --yes > "$WORK/remote-copy.log"
for _ in $(seq 1 300); do [[ -f "$REMOTE/destination/uploaded" ]] && break; sleep 0.05; done
cmp "$REMOTE/uploaded" "$REMOTE/destination/uploaded"
"$CLI" rm 'CLI test' uploaded --yes
[[ ! -f "$REMOTE/uploaded" ]]
if "$CLI" ls 'CLI test' ../ > "$WORK/escape.log" 2>&1; then echo 'FAIL: profile root escaped'; exit 1; fi

printf '%s\n' '{"speed_limits_on":true,"speed_limit_kb":2048}' > "$WORK/config/owlery/settings.json"
# A move still has work to do after publishing the copy. Ctrl+C at that
# point must not promise to keep an original the daemon is about to remove.
python3 - "$CLI" "$WORK/local" "$REMOTE" <<'PY'
import pathlib, signal, subprocess, sys, time

cli, local, remote = sys.argv[1], pathlib.Path(sys.argv[2]), pathlib.Path(sys.argv[3])
data = b"move" * (1024 * 1024)
for phase in ("early", "late"):
    name = f"interrupt-{phase}"
    source, target = local / name, remote / name
    source.write_bytes(data)
    with subprocess.Popen([cli, "mv", "CLI test", name, name, "--yes"],
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True) as proc:
        for _ in range(800):
            if proc.poll() is not None:
                raise AssertionError(proc.stdout.read())
            if phase == "early" and any(remote.glob(".owlery-upload-*.filepart")):
                break
            if phase == "late" and target.exists():
                break
            time.sleep(0.025)
        else:
            proc.terminate()
            raise AssertionError(f"never reached {phase} interrupt")
        proc.send_signal(signal.SIGINT)
        message = proc.communicate(timeout=15)[0]
        assert proc.returncode != 0, message
    if phase == "early":
        assert "cancelled queued work" in message, message
        assert source.read_bytes() == data and not target.exists()
    else:
        assert "may still finish" in message and "cancelled queued work" not in message, message
        for _ in range(800):
            if not source.exists():
                break
            time.sleep(0.025)
        assert not source.exists() and target.read_bytes() == data
print("PASS: Ctrl+C cancels a pending move and warns when the final request is in progress")
PY

# Interrupt a guarded download while its destination still holds the old file.
# Matching bytes alone would also pass if the daemon retransmitted everything.
head -c 16777216 /dev/urandom > "$REMOTE/large"
printf 'old destination\n' > "$WORK/local/resumed"
"$CLI" cp 'CLI test' resumed large --download --replace --yes --detach
part_size=0
for _ in $(seq 1 400); do
    part=$(find "$WORK/local" -type f -name '*.filepart' -print -quit)
    if [[ -n "$part" ]]; then
        part_size=$(stat -c %s "$part" 2>/dev/null || echo 0)
        (( part_size >= 1048576 )) && break
    fi
    sleep 0.025
done
(( part_size >= 1048576 )) || { echo 'FAIL: no in-progress download found'; exit 1; }
kill -KILL "$DPID"
wait "$DPID" 2>/dev/null || true
DPID=
stopped_size=$(stat -c %s "$part")
(( stopped_size >= part_size ))
cmp "$WORK/local/resumed" <(printf 'old destination\n')
start_daemon "$WORK/recovery.log"
for _ in $(seq 1 900); do
    # The rename publishes the file before the worker logs its result and
    # clears staging. Wait for the completion event as well.
    if [[ $(stat -c %s "$WORK/local/resumed") == 16777216 ]] && grep -Eq -- 'finished' "$WORK/recovery.log"; then break; fi
    sleep 0.05
done
cmp "$REMOTE/large" "$WORK/local/resumed"
[[ -z $(find "$WORK/local" -name '.owlery-download-*' -print -quit) ]] || { echo 'FAIL: orphaned download staging directory'; exit 1; }
resumed_from=$(sed -n 's/.*finished (resumed).*resumed_from=\([0-9]*\).*/\1/p' "$WORK/recovery.log" | tail -1)
(( ${resumed_from:-0} == stopped_size )) || { echo "FAIL: kept $stopped_size bytes, resumed from ${resumed_from:-0}"; exit 1; }
rm "$WORK/local/resumed"
printf 'PASS: CLI profiles/list/dry-run/copy/replace/move/delete/remote-copy, approvals, root boundaries, and download recovery. Logs: %s\n' "$WORK"
)
