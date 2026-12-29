#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# First launch to two verified files. No existing display, bus, rig, keyring
# or settings. Point OWLERY_TEST_BIN_DIR at an extracted package's usr/bin
# to exercise the same path on the release binaries. Or pass --flatpak
# to run the bundle installed in FLATPAK_USER_DIR (read-only for the test).
set -euo pipefail
# The checks below read log fields. ANSI colors would split them.
export NO_COLOR=1
umask 077
repo=$(cd "$(dirname "$0")/../.." && pwd)
bin=${OWLERY_TEST_BIN_DIR:-$repo/target/debug}
flatpak=
if [[ ${1:-} == --flatpak ]]; then flatpak=1; shift; fi
if (($#)); then echo "Usage: $0 [--flatpak]" >&2; exit 2; fi
export LC_ALL=C.UTF-8
for tool in ssh-keygen sshd sway swaymsg grim wtype dbus-daemon busctl python3 jq ${flatpak:+flatpak}; do
  command -v "$tool" >/dev/null || { echo "Missing $tool" >&2; exit 2; }
done
if [[ -n $flatpak ]]; then
  export FLATPAK_USER_DIR=${FLATPAK_USER_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/flatpak}
  portal=${FLATPAK_PORTAL:-/usr/lib/flatpak-portal}
  [[ -x $portal ]] || { echo "Set FLATPAK_PORTAL to the flatpak-portal binary." >&2; exit 2; }
  # /tmp is private inside Flatpak. The SSH server, GTK and the separate
  # daemon must be able to see the same throwaway home directory.
  work=$(mktemp -d "$HOME/.owlery-first.XXXXXXXX")
else
  for program in owlery owlery-daemon owlery-askpass; do
    [[ -x $bin/$program ]] || { echo "Missing $bin/$program. Run cargo build --workspace." >&2; exit 2; }
  done
  work=$(mktemp -d /tmp/owlery-first.XXXXXXXX)
fi
shots=$work/shots
if [[ -n ${OWLERY_UITEST_WORK:-} ]]; then shots=$OWLERY_UITEST_WORK/shots; fi
pids=()
cleanup() {
  local s=$?
  if ((s)); then
    echo "First transfer failed. Last events" >&2
    tail -n 10 "$work"/*.log >&2 || true
  fi
  for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
  wait || true
  rm -rf "$work" "$runtime"
}
# The Flatpak proxy appends a long socket name. Keep the private runtime
# short even when the home directory is deep in a build directory.
runtime=$(mktemp -d /tmp/owlery-bus.XXXXXXXX)
trap cleanup EXIT
export HOME=$work/local XDG_RUNTIME_DIR=$runtime TMPDIR=$work
export XDG_CONFIG_HOME=$work/config XDG_STATE_HOME=$work/state XDG_DATA_HOME=$work/data XDG_CACHE_HOME=$work/cache
unset AT_SPI_BUS_ADDRESS DBUS_STARTER_ADDRESS DBUS_STARTER_BUS_TYPE DISPLAY WAYLAND_DISPLAY SWAYSOCK HYPRLAND_INSTANCE_SIGNATURE SSH_AUTH_SOCK SSH_ASKPASS SSH_ASKPASS_REQUIRE
unset OWLERY_SSH_CONFIG OWLERY_TEST_ANY_CALLER DBUS_SESSION_BUS_ADDRESS GTK_THEME GDK_SCALE GDK_DPI_SCALE
export WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman
export GTK_A11Y=none GDK_BACKEND=wayland GSK_RENDERER=cairo GSETTINGS_BACKEND=memory
export XDG_CURRENT_DESKTOP=sway XDG_SESSION_TYPE=wayland
mkdir -p "$HOME/.ssh" "$work/server" "$XDG_RUNTIME_DIR" "$shots"

until_ready() {
  for ((i=0; i<160; ++i)); do
    if "$@"; then return 0; fi
    sleep .1
  done
  echo "Timed out waiting for $*" >&2
  exit 1
}
cat > "$work/bus.conf" <<CFG
<busconfig>
 <type>session</type><listen>unix:path=$runtime/bus</listen><auth>EXTERNAL</auth>
 <policy context="default"><allow own="*"/><allow send_destination="*"/><allow receive_sender="*"/></policy>
</busconfig>
CFG
dbus-daemon --config-file="$work/bus.conf" --nofork >"$work/bus.log" 2>&1 &
bus_pid=$!
pids+=("$bus_pid")
export DBUS_SESSION_BUS_ADDRESS=unix:path=$runtime/bus
until_ready test -S "$runtime/bus"
cat > "$work/sway.conf" <<CFG
xwayland disable
output * mode 1024x600
seat * fallback true
default_border none
default_floating_border none
floating_minimum_size 1 x 1
focus_follows_mouse no
CFG
sway -c "$work/sway.conf" >"$work/sway.log" 2>&1 &
wm=$!
pids+=("$wm")
export SWAYSOCK=$XDG_RUNTIME_DIR/sway-ipc.$UID.$wm.sock
until_ready test -S "$SWAYSOCK"
# Only send input through this compositor's private socket.
socket=("$XDG_RUNTIME_DIR"/wayland-*)
[[ -S ${socket[0]} ]]
export WAYLAND_DISPLAY=${socket[0]##*/}
keys() { wtype -s 180 "$@" -s 240; }
focused() { swaymsg -t get_tree | jq -e '..|objects | select(.focused? and .app_id=="io.owlery.Owlery")' >/dev/null; }
screen=$(swaymsg -t get_outputs | jq -ce '.[] | select(.active) | .rect')
shot() {
  until_ready focused
  # Let Sway position the window. Centering it here used to hide both a
  # clipped Connect button and a queue that opened below the screen.
  sleep .25
  local rect
  rect=$(swaymsg -t get_tree | jq -ce '..|objects | select(.focused? and .app_id=="io.owlery.Owlery") | .rect')
  if ! jq -e --argjson s "$screen" '.x >= $s.x and .y >= $s.y and
      .x+.width <= $s.x+$s.width and .y+.height <= $s.y+$s.height' <<<"$rect" >/dev/null; then
    echo "$1 is partly off screen. Window $rect on $screen" >&2
    exit 1
  fi
  grim -g "$(jq -r '"\(.x),\(.y) \(.width)x\(.height)"' <<<"$rect")" "$shots/$1.png"
}

port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
ssh-keygen -q -t ed25519 -N '' -C test -f "$work/host"
ssh-keygen -q -t ed25519 -N 'temporary fixture' -C test -f "$HOME/.ssh/test"
cat > "$work/sshd_config" <<CFG
ListenAddress 127.0.0.1
Port $port
PidFile $work/sshd.pid
HostKey $work/host
AuthorizedKeysFile $HOME/.ssh/test.pub
PasswordAuthentication no
KbdInteractiveAuthentication no
StrictModes no
UsePAM no
DisableForwarding yes
AllowUsers $(id -un)
Subsystem sftp internal-sftp -d $work/server
ForceCommand internal-sftp -d $work/server
CFG
"$(command -v sshd)" -f "$work/sshd_config" -D -e >"$work/sshd.log" 2>&1 &
pids+=($!)
until_ready test -f "$work/sshd.pid"
cat > "$HOME/.ssh/config" <<CFG
Host studio
    HostName 127.0.0.1
    Port $port
    User $(id -un)
    IdentityFile $HOME/.ssh/test
    IdentitiesOnly yes
    IdentityAgent none
    UserKnownHostsFile $HOME/.ssh/known_hosts
    GlobalKnownHostsFile /dev/null
CFG
chmod 600 "$HOME/.ssh/config"
printf 'A letter from here.\n' > "$HOME/letter.txt"
printf 'A reply from there.\n' > "$work/server/reply.txt"
if [[ -n $flatpak ]]; then
  export XDG_DESKTOP_PORTAL_DIR=$work
  "$portal" >"$work/portal.log" 2>&1 &
  pids+=($!)
  portal_ready() { busctl --user status org.freedesktop.portal.Flatpak >/dev/null 2>&1; }
  until_ready portal_ready
  run=(flatpak --user run --env=GTK_A11Y=none --env=GSK_RENDERER=cairo --env=GSETTINGS_BACKEND=memory)
  window=("${run[@]}" io.owlery.Owlery)
  helper=("${run[@]}" --command=owlery-askpass --env=OWLERY_ASK_TAG=studio io.owlery.Owlery)
else
  "$bin/owlery-daemon" >"$work/service.log" 2>&1 &
  daemon_pid=$!
  pids+=("$daemon_pid")
  until_ready grep -q 'listening on' "$work/service.log"
  window=("$bin/owlery")
  helper=("$bin/owlery-askpass")
fi
"${window[@]}" >"$work/window.log" 2>&1 &
app_pid=$!
pids+=("$app_pid")
event() { until_ready grep -Fq "$1" "$work/window.log"; }
event 'asking which shape'
shot connect
# On a short screen the pane choice starts below the fold. Reach it
# from the address, change it both ways, then type back in the address.
settings=$XDG_CONFIG_HOME/owlery/settings.json
if [[ -n $flatpak ]]; then settings=$HOME/.var/app/io.owlery.Owlery/config/owlery/settings.json; fi
keys -k Tab -s 130 -k Tab -s 130 -k Tab -s 150 -k Down
shot single-pane
jq -e '.pane_mode_chosen and .single_pane' "$settings" >/dev/null
keys -k Up
jq -e '.pane_mode_chosen and (.single_pane == false)' "$settings" >/dev/null
keys -M shift -k ISO_Left_Tab -s 130 -k ISO_Left_Tab -s 130 -k ISO_Left_Tab -m shift
keys 'studio' -s 160 -k Return
event 'verdict="unknown"'
shot fingerprint
[[ ! -s $HOME/.ssh/known_hosts ]]
if grep -q 'asking for a credential' "$work/window.log"; then
  echo "A credential was requested before host key confirmation." >&2
  exit 1
fi
# Enter at an unknown key must cancel, even if the user reflexively
# presses it a second time after typing the address.
keys -k Return -s 300
shot cancelled
[[ ! -s $HOME/.ssh/known_hosts ]]
keys 'studio' -s 160 -k Return
asked_twice() { [[ $(grep -Fc 'verdict="unknown"' "$work/window.log") -eq 2 ]]; }
until_ready asked_twice
shot second-attempt
# Left explicitly chooses Trust.
keys -k Left
shot trust
keys -k space
until_ready test -s "$HOME/.ssh/known_hosts"
grep -qF "$(cut -d' ' -f2 "$work/host.pub")" "$HOME/.ssh/known_hosts"
event 'asking for a credential'
shot passphrase
keys 'wrong fixture' -k Return
event 'connect failed'
shot failed
# Try again checks the host key again. The key is still trusted, so the
# user should go straight to a fresh passphrase prompt.
keys -k Left -k space
asked_again() { [[ $(grep -Fc 'asking for a credential' "$work/window.log") -eq 2 ]]; }
until_ready asked_again
grep -Fq 'verdict="trusted"' "$work/window.log"
shot retry
keys 'temporary fixture' -k Return
event 'connected host=studio'
shot connected

# Even after a successful login, executing the helper from a shell must
# produce no credential. The real ssh process already used this same binary.
if OWLERY_ASK_TAG=studio timeout 8 "${helper[@]}" "Enter passphrase for key '$HOME/.ssh/test':" \
     >"$work/answer" 2>"$work/declined"; then exit 1; fi
[[ ! -s $work/answer ]]
grep -q AccessDenied "$work/declined"
bus() { busctl --user --timeout=5 call io.owlery.Daemon /io/owlery/Daemon "$@"; }
if bus io.owlery.Secrets1 CredentialUses s studio >"$work/refusal.log" 2>&1; then
  echo "An unrelated bus client got a guarded reply." >&2
  exit 1
fi
grep -qiE 'Only .*window|access denied' "$work/refusal.log"
keys -k Tab -s 150 letter -s 200 -k F5
until_ready test -f "$work/server/letter.txt"
cmp "$HOME/letter.txt" "$work/server/letter.txt"
keys -k Tab -s 150 reply -s 200 -k F5
until_ready test -f "$HOME/reply.txt"
cmp "$work/server/reply.txt" "$HOME/reply.txt"
shot completed
swaymsg '[app_id="io.owlery.Owlery"] kill' >/dev/null
stopped() { ! kill -0 "$1" 2>/dev/null; }
until_ready stopped "$app_pid"
queue_finished() {
  bus io.owlery.Queue1 List >"$work/final.log" &&
    [[ $(grep -o '"done"' "$work/final.log" | wc -l) == 2 ]]
}
until_ready queue_finished
# Closing the window must keep the daemon alive. Ending the whole
# session must stop it, otherwise an old process can still work the queue.
if [[ -n $flatpak ]]; then
  # The helper and closed window can still have entries in Flatpak's
  # bookkeeping. Observe the actual daemon, not a wrapper on its way out.
  find_daemon() {
    local child app pid
    local -a children
    flatpak ps --columns=child-pid,application >"$work/sandboxes.log" || return 1
    while read -r child app; do
      [[ $app == io.owlery.Owlery && $child =~ ^[1-9][0-9]*$ ]] || continue
      # With a private PID namespace this is bubblewrap's init and the
      # daemon is its immediate child. /proc lists children without a newline.
      children=()
      read -ra children 2>/dev/null <"/proc/$child/task/$child/children" || true
      for pid in "$child" "${children[@]}"; do
        if grep -qx owlery-daemon "/proc/$pid/comm" 2>/dev/null; then
          daemon_pid=$pid
          return 0
        fi
      done
    done <"$work/sandboxes.log"
    return 1
  }
  until_ready find_daemon
fi
kill -0 "$daemon_pid"
if [[ -z $flatpak ]]; then
  # A queue-only job can ask for a key before anyone opens a window.
  # Restart our native service to clear its in-memory answer. Only the
  # real window can read the pending question and it must ask just once.
  kill "$daemon_pid"
  wait "$daemon_pid" || true
  "$bin/owlery-daemon" >"$work/restarted.log" 2>&1 &
  daemon_pid=$!
  pids+=("$daemon_pid")
  until_ready grep -q 'listening on' "$work/restarted.log"
  bus io.owlery.Queue1 Enqueue ssss download-new studio "$HOME/replayed" "$work/server/reply.txt" >"$work/enqueued.log"
  one_prompt() { [[ $(bus io.owlery.Secrets1 Pending) = 'at 1 '* ]]; }
  until_ready one_prompt
  if bus io.owlery.Secrets1 PendingQuestions >"$work/pending-refusal.log" 2>&1; then
    echo "An unrelated client could read a pending question." >&2
    exit 1
  fi
  grep -qiE 'Only .*window|access denied' "$work/pending-refusal.log"
  "${window[@]}" >"$work/reopened.log" 2>&1 &
  app_pid=$!
  pids+=("$app_pid")
  until_ready grep -Fq 'asking for a credential' "$work/reopened.log"
  until_ready focused
  shot pending
  keys 'temporary fixture' -k Return
  until_ready test -f "$HOME/replayed"
  cmp "$HOME/replayed" "$work/server/reply.txt"
  [[ $(grep -Fc 'asking for a credential' "$work/reopened.log") == 1 ]]
  swaymsg '[app_id="io.owlery.Owlery"] kill' >/dev/null
  until_ready stopped "$app_pid"
  kill -0 "$daemon_pid"
  echo "PASS. A pending queue prompt was shown once on reopening."
fi
kill "$bus_pid"
until_ready stopped "$daemon_pid"
echo "PASS. First trust, encrypted key, caller checks, byte-identical transfers and daemon lifetime."
