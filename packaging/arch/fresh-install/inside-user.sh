#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Runs as the user who has just installed the package (see run.sh). Nothing here
# starts or enables the daemon by hand: whether it comes up by itself is the
# first thing being tested.
set -uo pipefail
cd "$HOME" || exit 1
pass() { echo "PASS: $*"; }
fail() { echo "FAIL: $*"; }
note() { echo "NOTE: $*"; }
bus() { busctl --user call io.owlery.Daemon /io/owlery/Daemon "$@"; }
sha() { sha256sum "$1" | cut -d' ' -f1; }
DROP=/srv/drop

echo "-- what was installed"
if [ -s /usr/share/doc/owlery/BETA.md ] && [ -s /usr/share/licenses/owlery/LICENSE ]; then
  pass "the beta guide and license are installed"
else
  fail "missing beta guide or license"
fi
systemd-analyze --user verify /usr/lib/systemd/user/owlery-daemon.service > verify.log 2>&1
grep -q owlery-daemon verify.log && fail "systemd-analyze has a complaint about the unit: $(grep owlery-daemon verify.log | head -1)" \
  || pass "systemd-analyze --user verify is clean for the unit"
desktop-file-validate /usr/share/applications/io.owlery.Owlery.desktop \
  && pass "the desktop entry validates" || fail "the desktop entry does not validate"
[ -x /usr/bin/owlery-askpass ] && [ "$(dirname "$(command -v owlery-daemon)")" = /usr/bin ] \
  && pass "owlery-askpass sits beside owlery-daemon" || fail "owlery-askpass is not beside the daemon"
version=$(pacman -Q owlery | cut -d' ' -f2)
for program in owlery owlery-cli owlery-daemon; do
  [ "$(timeout 5 "$program" --version)" = "$program ${version%-*} beta" ] \
    && pass "$program reports the installed version" || fail "$program --version"
done
[ "$(systemctl --user is-active owlery-daemon)" = inactive ] \
  && pass "nothing is running before first use" || fail "the daemon was running before anything asked for it"

echo "-- first use starts the daemon (D-Bus activation, through systemd)"
if bus io.owlery.Queue1 List > activation.log 2>&1; then
  pass "the first bus call was answered: $(cat activation.log)"
else
  fail "the first bus call failed: $(cat activation.log)"
fi
[ "$(systemctl --user is-active owlery-daemon)" = active ] \
  && pass "the answer came from owlery-daemon.service, not a bare process" \
  || fail "owlery-daemon.service is not active after activation"
pid=$(systemctl --user show -p MainPID --value owlery-daemon)
exe=$(readlink "/proc/$pid/exe" 2>/dev/null)
[ "$exe" = /usr/bin/owlery-daemon ] && pass "it runs $exe" || fail "it runs '$exe'"
# Inside the unit's sandbox /usr is read-only; outside it would not be for root,
# and for this user the telling sign is the separate mount namespace.
[ -n "$pid" ] && [ -e "/proc/$pid/ns/mnt" ] && [ "$(readlink "/proc/$pid/ns/mnt")" != "$(readlink /proc/self/ns/mnt)" ] \
  && pass "the daemon is in its own mount namespace (the unit's sandbox is in force)" \
  || fail "the daemon shares our mount namespace: the sandbox is not in force"

mkdir -p .config/owlery local
cat > .config/owlery/bookmarks.json <<EOF
{"items":[
 {"name":"Fresh","host":"fresh","local":"$HOME/local","remote":"$DROP"},
 {"name":"Fresh password","host":"fresh-pw","local":"$HOME/local","remote":"$DROP"}
]}
EOF

echo "-- upload and download, key authentication"
head -c 5000000 /dev/urandom > local/up.bin
if timeout 60 owlery-cli cp Fresh up.bin up.bin --yes > cp-up.log 2>&1 && [ "$(sha local/up.bin)" = "$(sha $DROP/up.bin 2>/dev/null)" ]; then
  pass "upload: 5 MB arrived byte-identical (checked on the server's disk)"
else
  fail "upload: $(tail -2 cp-up.log | tr '\n' ' ')"
fi
if timeout 60 owlery-cli cp Fresh down.bin up.bin --download --yes > cp-down.log 2>&1 && [ "$(sha local/up.bin)" = "$(sha local/down.bin 2>/dev/null)" ]; then
  pass "download: the same 5 MB came back byte-identical"
else
  fail "download: $(tail -2 cp-down.log | tr '\n' ' ')"
fi
# Straight to the queue for this one: the CLI keeps a profile inside its saved
# folder, and /tmp is where a sandbox once swallowed downloads and reported success.
bus io.owlery.Queue1 Enqueue ssss download fresh /tmp/owlery-tmp.bin $DROP/up.bin > enqueue-tmp.log 2>&1
for _ in $(seq 1 200); do [ -e /tmp/owlery-tmp.bin ] && break; sleep 0.1; done
[ "$(sha local/up.bin)" = "$(sha /tmp/owlery-tmp.bin 2>/dev/null)" ] \
  && pass "download to /tmp: the file is really there, outside the daemon's sandbox" \
  || fail "download to /tmp: not visible outside the sandbox. $(cat enqueue-tmp.log)"

# The same session bus the packaged service uses, but a private Wayland
# socket. No inherited display or host input device.
echo "-- window and credential prompt (a password-only host)"
display_dir=$(mktemp -d)
cat > sway.conf <<EOF
xwayland disable
output * mode 1366x768
seat * fallback true
EOF
unset DISPLAY WAYLAND_DISPLAY SWAYSOCK
# Arch's sway has CAP_SYS_NICE. A container without it refuses to run
# that executable. Headless input needs no capabilities, so use a copy
# with ordinary user permissions.
install -m 700 /usr/bin/sway "$display_dir/sway"
XDG_RUNTIME_DIR="$display_dir" WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1 \
  "$display_dir/sway" -c "$HOME/sway.conf" > sway.log 2>&1 &
wpid=$!
for _ in $(seq 1 70); do
  socket=$(find "$display_dir" -type s -name 'wayland-*' -print -quit)
  [ -n "$socket" ] && break
  sleep 0.1
done
if [ ! -S "$socket" ]; then fail "headless desktop: $(tail -3 sway.log)"; exit 1; fi
export WAYLAND_DISPLAY=$socket GDK_BACKEND=wayland GSK_RENDERER=cairo GTK_A11Y=none
NO_COLOR=1 owlery > window.log 2>&1 &
opid=$!
trap 'kill "$opid" "$wpid" 2>/dev/null || true' EXIT
for _ in $(seq 1 100); do
  grep -q 'tab opened' window.log && break
  sleep .1
done
if grep -q 'tab opened' window.log && kill -0 "$opid" 2>/dev/null; then
  pass "installed Owlery window opened on Wayland"
else
  fail "window did not start: $(tail -3 window.log)"
fi
head -c 300000 /dev/urandom > local/pw.bin
timeout 90 owlery-cli cp 'Fresh password' pw.bin pw.bin --yes > cp-pw.log 2>&1 &
cli=$!
id=
for _ in $(seq 1 150); do
  # "at 1 7": an array of one question id.
  id=$(bus io.owlery.Secrets1 Pending 2>/dev/null | awk '$2 >= 1 {print $3}')
  [ -n "$id" ] && break
  kill -0 $cli 2>/dev/null || break
  sleep 0.2
done
if [ -n "$id" ]; then
  pass "ssh's password prompt reached the daemon through owlery-askpass (question $id)"
  # A bus client outside Owlery can list a question but cannot answer it.
  if ! bus io.owlery.Secrets1 ProvideSecret tsb "$id" 'wrong' false > provide.log 2>&1 &&
     grep -qiE 'access denied|only .*window' provide.log; then
    pass "a separate bus client could not answer the question"
  else
    fail "unrelated client was not denied: $(cat provide.log)"
  fi
  for _ in $(seq 1 100); do
    grep -q 'asking for a credential' window.log && break
    sleep .1
  done
  if grep -q 'asking for a credential' window.log; then
    wtype -s 500 'correct horse battery' -s 180 -k Return || fail "could not enter the fixture password"
  else
    fail "the window never showed the password prompt"
  fi
else
  fail "no credential question appeared: $(tail -2 cp-pw.log | tr '\n' ' ')"
fi
if wait $cli && [ "$(sha local/pw.bin)" = "$(sha $DROP/pw.bin 2>/dev/null)" ]; then
  pass "answered once, the password-authenticated upload arrived byte-identical"
  # The credential is now available to Owlery's ssh on both sides of the
  # service sandbox. A shell invoking the same helper may not retrieve it.
  if OWLERY_ASK_TAG=fresh-pw timeout 5 owlery-askpass "remotepw@127.0.0.1's password:" \
       > "$display_dir/answer" 2> helper.log || [ -s "$display_dir/answer" ] ||
       ! grep -qi 'AccessDenied' helper.log; then
    fail "the password helper did not refuse a direct invocation"
  else
    pass "a directly invoked helper cannot read a cached password"
  fi
  rm -f "$display_dir/answer"
  timeout 10 owlery fresh-pw "$DROP" >> second.log 2>&1
  for _ in $(seq 1 100); do
    grep -q 'host key checked host=fresh-pw verdict="trusted"' window.log && break
    sleep .1
  done
  if grep -q 'host key checked host=fresh-pw verdict="trusted"' window.log; then
    wtype -s 350 -k space || fail "could not choose Connect"
  else
    fail "the window did not recognize the fixture host key"
  fi
  for _ in $(seq 1 150); do
    grep -q 'connected host=fresh-pw' window.log && break
    sleep .1
  done
  if grep -q 'connected host=fresh-pw' window.log &&
     [ "$(grep -c 'asking for a credential' window.log)" = 1 ]; then
    pass "the installed window browses the same server without a second prompt"
  else
    fail "the installed window could not reuse the credential for browsing"
  fi
else
  fail "password upload: $(tail -2 cp-pw.log | tr '\n' ' ')"
fi

# Closing the window must leave the transfer daemon in charge.
kill "$opid" "$wpid" 2>/dev/null
wait "$opid" "$wpid" 2>/dev/null
trap - EXIT

# Start a large transfer, SIGKILL the daemon once a part file has real bytes in
# it, and expect systemd to bring it back and the job to finish by itself.
interrupted() {
  local what=$1 direction=$1 local_path=$2 remote_path=$3 name=$4 dest_dir src
  if [ "$direction" = upload ]; then dest_dir=$(dirname "$remote_path"); src=$local_path
  else dest_dir=$(dirname "$local_path"); src=$remote_path; fi
  echo "-- interrupted $what: SIGKILL the daemon mid-transfer"
  # Straight to the queue, as the window does. The id is the last word of "t 5".
  local job; job=$(bus io.owlery.Queue1 Enqueue ssss "$direction-new" fresh "$local_path" "$remote_path" 2> "enqueue-$what.log" | awk '{print $2}')
  [ -n "$job" ] || { fail "$what: could not enqueue: $(cat "enqueue-$what.log")"; return; }
  local part='' size=0 done_bytes=0 n=0
  for _ in $(seq 1 600); do
    n=$((n + 1))
    part=$(find "$dest_dir" -maxdepth 2 -type f \
      \( -name '.owlery-upload-*.filepart' -o -path '*/.owlery-download-*/file.filepart' \) -print -quit 2>/dev/null)
    [ -n "$part" ] && size=$(stat -c %s "$part" 2>/dev/null || echo 0)
    # The job's row is [id, direction, host, local, remote, state, detail, bytes_done, ...].
    done_bytes=$(busctl --user --json=short call io.owlery.Daemon /io/owlery/Daemon io.owlery.Queue1 List 2>/dev/null \
      | grep -o "\[$job,[^]]*\]" | cut -d, -f8)
    [ "$n" = 20 ] && ls -la "$dest_dir" > "during-$what.log" 2>&1
    [ "${size:-0}" -ge 67108864 ] && break
    [ -e "$dest_dir/$name" ] && break
    sleep 0.05
  done
  if [ -e "$dest_dir/$name" ] || [ "${size:-0}" -lt 67108864 ]; then
    fail "$what: finished before it could be interrupted (part: '${part:-none}', $size bytes; the queue said ${done_bytes:-nothing}). One second in, the folder held: $(tr '\n' ';' < "during-$what.log" 2>/dev/null | cut -c1-400)"
    return
  fi
  local old; old=$(systemctl --user show -p MainPID --value owlery-daemon)
  systemctl --user kill -s KILL owlery-daemon
  sleep 0.3
  local kept; kept=$(stat -c %s "$part" 2>/dev/null || echo 0)
  [ "$kept" -gt 0 ] && pass "$what: killed at $kept bytes; the part file $(basename "$part") was kept" \
    || fail "$what: the part file did not survive the kill"
  for _ in $(seq 1 100); do
    [ "$(systemctl --user is-active owlery-daemon)" = active ] && [ "$(systemctl --user show -p MainPID --value owlery-daemon)" != "$old" ] && break
    sleep 0.1
  done
  [ "$(systemctl --user is-active owlery-daemon)" = active ] \
    && pass "$what: systemd restarted the daemon (pid $old -> $(systemctl --user show -p MainPID --value owlery-daemon))" \
    || { fail "$what: the daemon did not come back"; return; }
  # The earliest size seen after the restart says whether it continued or began again.
  local smallest='' current
  # Allow a slow builder to finish the 2 GiB copy. Look for truncation
  # throughout the transfer, including after the first sample.
  for _ in $(seq 1 3600); do
    [ -e "$dest_dir/$name" ] && break
    if current=$(stat -c %s "$part" 2>/dev/null) &&
       { [ -z "$smallest" ] || [ "$current" -lt "$smallest" ]; }; then
      smallest=$current
    fi
    sleep 0.05
  done
  if [ -e "$dest_dir/$name" ] && [ "$(sha "$src")" = "$(sha "$dest_dir/$name")" ]; then
    pass "$what: finished without being asked, byte-identical ($(stat -c %s "$src") bytes)"
  else
    fail "$what: did not finish intact. Queue: $(bus io.owlery.Queue1 List 2>&1 | cut -c1-400)"
  fi
  if [ -n "$smallest" ] && [ "$smallest" -ge "$kept" ]; then
    pass "$what: resumed, not restarted (part file was never smaller than the $kept bytes kept)"
  else
    fail "$what: could not show a resume from file sizes (kept $kept, smallest after restart '${smallest:-nothing}')"
  fi
  [ -n "$part" ] && [ ! -e "$part" ] && \
    [ -z "$(find "$dest_dir" -maxdepth 1 \( -name '.owlery-upload-*' -o -name '.owlery-download-*' \) -print -quit)" ] \
    && pass "$what: no part file left behind" || fail "$what: a part file was left behind"
}
head -c 2147483648 /dev/urandom > local/big-up.bin
interrupted upload "$HOME/local/big-up.bin" $DROP/big-up.bin big-up.bin
ssh -o BatchMode=yes fresh "head -c 2147483648 /dev/urandom > $DROP/big-down.bin"
interrupted download "$HOME/local/big-down.bin" $DROP/big-down.bin big-down.bin

echo "-- the daemon's own account of the run"
journalctl --user -u owlery-daemon --no-pager -o cat > daemon.log 2>&1
echo "   $(wc -l < daemon.log) journal lines; errors and warnings:"
grep -iE 'error|warn|panic|refus' daemon.log | cut -c1-200 | sort | uniq -c | sort -rn | head -12 | sed 's/^/   /'
grep -qi panic daemon.log && fail "the daemon panicked during the run" || pass "no panic in the daemon's log"
rm -f local/big-up.bin local/big-down.bin
