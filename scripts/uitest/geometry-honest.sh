#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Window-size memory on a compositor whose states are true: GNOME's or KDE's.
#
#   ./scripts/uitest/geometry-honest.sh mutter
#   ./scripts/uitest/geometry-honest.sh kwin
#
# `geometry.sh` can only prove that Owlery records *nothing* on Hyprland, which
# calls every window maximized and tiled. Recording itself — a size the user
# dragged to is written, maximize keeps the floating size under it, a tile is
# not a size — was unit-tested and nothing more until this script. Run on
# 2026-11-02 against mutter 51.1 and KWin 6.8.1, it found that leaving a tile
# or maximized wrote the compositor's size down as the user's: the clamp
# written back over the remembered size, and on mutter a size of its own
# invention (see `window_size::by_hand`).
#
# **It needs no desktop and touches none.** The compositor runs headless
# (mutter `--headless`, KWin `--virtual`) inside `dbus-run-session`, so its
# input API, Owlery's daemon and every bus name are on a private bus; the
# window is drawn into memory. Keys reach mutter through its own
# `org.gnome.Mutter.RemoteDesktop` on that bus (`mutter_keys.py`) and KWin is
# driven by its scripting API — nothing goes through `/dev/uinput`, `wtype` or
# the user's compositor. State and config are a scratch directory; the real
# `window.json` is checked unchanged at the end.
#
# **It needs no rig either**: it starts its own sshd on a free loopback port
# with its own keys, so it neither needs `spike/rig/setup.sh` nor disturbs a
# rig that is up. The browser is reached without a keypress by the
# reopen-last-tabs setting, whose host-key check passes silently for a key
# already in known_hosts.
#
# Requires: mutter or kwin_wayland, sshd, python3 with GObject (mutter
# depends on it), foot (a second window, for the focus check),
# and a fresh `cargo build`.
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
C=${1:-}
case $C in
  mutter|kwin) ;;
  *) echo "usage: $0 mutter|kwin"; exit 2 ;;
esac

if [ "${OWLERY_HONEST_INNER:-}" != 1 ]; then
  # shellcheck source=preflight.sh
  . "$HERE/preflight.sh"
  uitest_fresh_build "$REPO" || exit 1
  for bin in owlery owlery-daemon owlery-askpass; do
    [ -x "$REPO/target/debug/$bin" ] || { echo "ABORT: target/debug/$bin missing — run: cargo build"; exit 1; }
  done
  case $C in
    mutter) need=(mutter foot) ;;
    kwin) need=(kwin_wayland foot) ;;
  esac
  for tool in "${need[@]}" /usr/bin/sshd busctl dbus-run-session; do
    command -v "$tool" >/dev/null || { echo "ABORT: $tool is not installed"; exit 1; }
  done
  REAL=${XDG_STATE_HOME:-$HOME/.local/state}/owlery/window.json
  before=$(stat -c %Y "$REAL" 2>/dev/null || echo none)
  # Everything that could reach the real desktop is removed, not overridden:
  # with WAYLAND_DISPLAY set, KWin picks its nested backend and opens a window
  # on the screen it was started from. The Qt variables are this desktop's,
  # and a KDE compositor exits silently with them.
  # A bus with no service directories, so nothing can be activated on it.
  # With the stock session config the first run started xdg-desktop-portal,
  # which started this desktop's Hyprland and GTK portal backends — processes
  # able to put a dialog on the real screen, for a test that promises nothing
  # reaches it. Nothing here needs activation: every service is started by name.
  BUSCONF=$(mktemp --suffix=.conf)
  cat > "$BUSCONF" <<'XML'
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
XML
  env -u WAYLAND_DISPLAY -u DISPLAY -u HYPRLAND_INSTANCE_SIGNATURE \
      -u QT_QPA_PLATFORMTHEME -u QT_QPA_PLATFORM -u XDG_SESSION_PATH -u XDG_SESSION_ID \
      OWLERY_HONEST_INNER=1 dbus-run-session --config-file="$BUSCONF" -- "$0" "$C"
  RC=$?
  rm -f "$BUSCONF"
  after=$(stat -c %Y "$REAL" 2>/dev/null || echo none)
  if [ "$before" = "$after" ]; then echo "  ok: the real window.json was not touched ($after)"
  else echo "  FAIL: the real window.json changed ($before -> $after)"; RC=1; fi
  [ $RC = 0 ] && echo "PASS ($C)" || echo "FAILED ($C)"
  exit $RC
fi

# ---------------------------------------------------------------- inside the private bus
WORK=${OWLERY_UITEST_WORK:-/tmp/owlery-uitest}/honest-$C
rm -rf "$WORK"; mkdir -p "$WORK/state/owlery" "$WORK/cfg/owlery" "$WORK/home" "$WORK/sshd/sandbox"
export HOME=$WORK/home XDG_STATE_HOME=$WORK/state XDG_CONFIG_HOME=$WORK/cfg
export GIO_USE_VFS=local GSETTINGS_BACKEND=memory GTK_A11Y=none NO_AT_BRIDGE=1
SIZEFILE=$WORK/state/owlery/window.json
SOCK=owlery-honest-$C-$$
W=1600 H=1000          # the virtual monitor, so the clamp is 1536x936
RC=0 PIDS=()
cleanup() {
  for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null; done 2>/dev/null
  [ -f "$WORK/sshd/sshd.pid" ] && kill "$(cat "$WORK/sshd/sshd.pid")" 2>/dev/null
  wait 2>/dev/null
  rm -f "$XDG_RUNTIME_DIR/$SOCK" "$XDG_RUNTIME_DIR/$SOCK.lock"
}
trap cleanup EXIT
check() { if [ "$2" = "$3" ]; then echo "  ok: $1 = $3"; else echo "  FAIL: $1 is '$2', expected '$3'"; RC=1; fi; }

# A private sshd, its key already known, so the host-key check passes silently.
S=$WORK/sshd
ssh-keygen -q -t ed25519 -f "$S/hostkey" -N '' -C owlery-honest-host
ssh-keygen -q -t ed25519 -f "$S/id" -N '' -C owlery-honest-client
cp "$S/id.pub" "$S/authorized_keys"; chmod 600 "$S"/hostkey "$S"/id "$S"/authorized_keys
PORT=$(python3 -c 'import socket;s=socket.socket();s.bind(("127.0.0.1",0));print(s.getsockname()[1])')
cat > "$S/sshd_config" <<CFG
Port $PORT
ListenAddress 127.0.0.1
HostKey $S/hostkey
AuthorizedKeysFile $S/authorized_keys
PidFile $S/sshd.pid
StrictModes no
PasswordAuthentication no
KbdInteractiveAuthentication no
PubkeyAuthentication yes
UsePAM no
Subsystem sftp $(ls /usr/lib/ssh/sftp-server /usr/libexec/openssh/sftp-server /usr/lib/openssh/sftp-server 2>/dev/null | head -1)
PerSourcePenalties no
CFG
cat > "$S/ssh_config" <<CFG
Host honest
    HostName 127.0.0.1
    Port $PORT
    User $USER
    IdentityFile $S/id
    IdentitiesOnly yes
    UserKnownHostsFile $S/known_hosts
    StrictHostKeyChecking yes
CFG
echo "[127.0.0.1]:$PORT $(cut -d' ' -f1,2 "$S/hostkey.pub")" > "$S/known_hosts"
/usr/bin/sshd -f "$S/sshd_config" -E "$S/sshd.log" || { echo "ABORT: sshd did not start"; exit 1; }
export OWLERY_SSH_CONFIG=$S/ssh_config

# The compositor, headless.
CLOG=$WORK/compositor.log
case $C in
  mutter) mutter --headless --wayland --no-x11 --virtual-monitor ${W}x$H --wayland-display "$SOCK" > "$CLOG" 2>&1 & ;;
  kwin) QT_FORCE_STDERR_LOGGING=1 XDG_CURRENT_DESKTOP=KDE \
          kwin_wayland --virtual --no-lockscreen --socket "$SOCK" --width $W --height $H > "$CLOG" 2>&1 & ;;
esac
PIDS+=($!)
for _ in $(seq 1 100); do [ -S "$XDG_RUNTIME_DIR/$SOCK" ] && break; sleep 0.1; done
[ -S "$XDG_RUNTIME_DIR/$SOCK" ] || { echo "ABORT: $C never opened $SOCK"; tail "$CLOG"; exit 1; }
# A compositor that opened a display instead of rendering into memory is
# the one thing this script must never do; stop at once if it has.
if ls -l "/proc/${PIDS[0]}/fd" 2>/dev/null | grep -q '/dev/dri/card\|/dev/tty\|/dev/input'; then
  echo "ABORT: $C opened a display or input device"; exit 1
fi
sleep 1
export WAYLAND_DISPLAY=$SOCK GDK_BACKEND=wayland

"$REPO/target/debug/owlery-daemon" > "$WORK/daemon.log" 2>&1 &
PIDS+=($!)
for _ in $(seq 1 100); do grep -q "listening on" "$WORK/daemon.log" 2>/dev/null && break; sleep 0.1; done
echo '{"reopen_tabs": true}' > "$WORK/cfg/owlery/settings.json"

# ---------------------------------------------------------------- the window
ALOG="" APID=""
clean() { sed 's/\x1b\[[0-9;]*m//g' "$ALOG"; }
await() { local i; for i in $(seq 1 $(( ${2:-20} * 10 ))); do clean | grep -q "$1" && return 0; sleep 0.1; done; return 1; }
# Launch: `browser` reopens last time's tab, anything else stays on the sheet.
launch() {
  ALOG=$WORK/app$1.log
  if [ "$2" = browser ]; then
    printf '{"tabs":[{"host":"honest","remote":"%s"}],"current":0}' "$S/sandbox" > "$WORK/state/owlery/workspace.json"
  else
    rm -f "$WORK/state/owlery/workspace.json"
  fi
  RUST_LOG=owlery=info,owlery_gtk::window_size=debug "$REPO/target/debug/owlery" > "$ALOG" 2>&1 &
  APID=$!
  if [ "$2" = browser ]; then
    await "restoring the window size" 30 || { echo "ABORT: the browser never opened"; tail -5 "$ALOG"; exit 1; }
  fi
  # Owlery's own settling time is 1.5 s, then the 400 ms debounce.
  sleep 3
}
quit() { kill "$APID" 2>/dev/null || true; wait "$APID" 2>/dev/null; APID=""; sleep 0.5; }
settle() { sleep 2; }
# A field of the size file, or "none" when there is no file.
saved() { python3 -c "
import json
try: print(str(json.load(open('$SIZEFILE'))['$1']).lower())
except FileNotFoundError: print('none')"; }
mtime() { stat -c %Y.%y "$SIZEFILE" 2>/dev/null || echo none; }
# A field of the last look Owlery took, from its debug line.
looked() { clean | grep 'the window settled' | tail -1 | sed -n "s/.*[{ ]$1: \([a-z0-9]*\).*/\1/p"; }
looks() { clean | grep -c 'the window settled'; }

# Each compositor's way of doing what a user does.
JSN=0
kwin_js() {
  JSN=$((JSN+1)); local f=$WORK/script$JSN.js
  printf 'const w = workspace.windowList().find(w => w.resourceClass == "io.owlery.Owlery");\n%s\n' "$1" > "$f"
  local id; id=$(busctl --user call org.kde.KWin /Scripting org.kde.kwin.Scripting loadScript ss "$f" "s$JSN" | awk '{print $2}')
  busctl --user call org.kde.KWin /Scripting/Script"$id" org.kde.kwin.Script run >/dev/null
  sleep 0.3
  busctl --user call org.kde.KWin /Scripting org.kde.kwin.Scripting unloadScript s "s$JSN" >/dev/null
}
# KWin's own idea of the client area, independent of what GTK says.
kwin_size() {
  local tag="SIZE$RANDOM"
  kwin_js "print('$tag ' + w.clientGeometry.width + 'x' + w.clientGeometry.height);"
  sleep 0.3; grep "$tag " "$CLOG" | tail -1 | awk '{print $NF}'
}
keys() { python3 "$HERE/mutter_keys.py" "$@"; }

# By hand: mutter's keyboard resize (Alt+F8). Its first arrow picks the edge
# and every press after moves it 10 px, so five Rights and three Downs are
# +40 and +20. KWin: the frame set to give exactly 1240x700 of client.
resize_by_hand() {
  case $C in
    mutter) keys alt+F8 Right Right Right Right Right Down Down Down Return
            EXPECT_W=$(( $1 + 40 )) EXPECT_H=$(( $2 + 20 )) ;;
    kwin) kwin_js 'const d = w.frameGeometry.height - w.clientGeometry.height;
                   w.frameGeometry = {x: 100, y: 80, width: 1240, height: 700 + d};'
          EXPECT_W=1240 EXPECT_H=700 ;;
  esac
  settle
}
maximize() { case $C in mutter) keys super+Up ;; kwin) kwin_js 'workspace.activeWindow = w; w.setMaximize(true, true);' ;; esac; settle; }
unmaximize() { case $C in mutter) keys super+Down ;; kwin) kwin_js 'w.setMaximize(false, false);' ;; esac; settle; }
tile() { case $C in mutter) keys super+Left ;; kwin) kwin_js 'workspace.activeWindow = w; workspace.slotWindowQuickTileLeft();' ;; esac; settle; }
untile() { case $C in mutter) keys super+Left ;; kwin) kwin_js 'w.tile = null;' ;; esac; settle; }
# Another window takes the focus and gives it back: a `state` notification
# with no size change, the path by which a clamp would be written back.
focus_away_and_back() {
  case $C in
    mutter) foot -o 'initial-window-size-pixels=400x300' sh -c 'sleep 2' >/dev/null 2>&1; settle ;;
    kwin) foot sh -c 'sleep 2' >/dev/null 2>&1 &
          local f=$!; sleep 1
          kwin_js 'workspace.activeWindow = w;'; wait $f; settle ;;
  esac
}

echo "== $C, headless on $SOCK, monitor ${W}x$H"

echo "== the connect card is never remembered"
launch 0 sheet
check "size file after the sheet" "$(saved width)" "none"
quit

echo "== a first browser: the first size, and nothing written for it"
launch 1 browser
clean | grep -q "restoring the window size width=1000 height=620 maximize=false" \
  && echo "  ok: nothing saved, so 1000x620" || { echo "  FAIL: the first restore did not ask for 1000x620"; RC=1; }
check "size file after Owlery's own grow" "$(saved width)" "none"
check "the window as first seen" "$(looked width)x$(looked height)" "1000x620"
check "states_mean_nothing on an honest compositor" "$(looked states_mean_nothing)" "false"

echo "== resized by hand: that exact size"
resize_by_hand 1000 620
check "saved size" "$(saved width)x$(saved height)" "${EXPECT_W}x$EXPECT_H"
check "saved maximized" "$(saved maximized)" "false"
[ $C = kwin ] && check "KWin's own client size" "$(kwin_size)" "${EXPECT_W}x$EXPECT_H"
CHOSEN_W=$EXPECT_W CHOSEN_H=$EXPECT_H

echo "== the focus leaves and comes back: nothing written"
m=$(mtime) n=$(looks)
focus_away_and_back
[ "$(looks)" -gt "$n" ] && echo "  ok: the focus change was looked at ($(( $(looks) - n )) looks)" \
  || { echo "  FAIL: no look after the focus change, so this proves nothing"; RC=1; }
check "size file mtime" "$(mtime)" "$m"

echo "== maximized: remembered, with the floating size kept under it"
maximize
check "the window" "$(looked maximized)" "true"
check "saved maximized" "$(saved maximized)" "true"
check "saved size" "$(saved width)x$(saved height)" "${CHOSEN_W}x$CHOSEN_H"

echo "== un-maximized: back to the floating size, not the card's"
unmaximize
check "the window" "$(looked width)x$(looked height)" "${CHOSEN_W}x$CHOSEN_H"
check "saved maximized" "$(saved maximized)" "false"
check "saved size" "$(saved width)x$(saved height)" "${CHOSEN_W}x$CHOSEN_H"

echo "== tiled and untiled: a tile is not a size anybody chose"
m=$(mtime)
tile
check "the window is tiled" "$(looked tiled)" "true"
check "size file mtime" "$(mtime)" "$m"
untile
check "the window is floating again" "$(looked tiled)" "false"
check "saved size" "$(saved width)x$(saved height)" "${CHOSEN_W}x$CHOSEN_H"
quit

echo "== relaunched: the chosen size comes back"
launch 2 browser
clean | grep -q "restoring the window size width=$CHOSEN_W height=$CHOSEN_H maximize=false" \
  && echo "  ok: asked for ${CHOSEN_W}x$CHOSEN_H" || { echo "  FAIL: the restore did not ask for ${CHOSEN_W}x$CHOSEN_H"; RC=1; }
check "the window" "$(looked width)x$(looked height)" "${CHOSEN_W}x$CHOSEN_H"
maximize
quit
echo "== relaunched after quitting maximized: maximized again"
launch 3 browser
clean | grep -q "maximize=true" && echo "  ok: asked to maximize" || { echo "  FAIL: the restore did not maximize"; RC=1; }
check "the window" "$(looked maximized)" "true"
check "saved size under it" "$(saved width)x$(saved height)" "${CHOSEN_W}x$CHOSEN_H"
quit

CW=$((W - 64)) CH=$((H - 64))
echo "== a size too big for this monitor: clamped, and the clamp never written back"
printf '{"width":2900,"height":1600,"maximized":false}' > "$SIZEFILE"
launch 4 browser
clean | grep -q "restoring the window size width=$CW height=$CH maximize=false" \
  && echo "  ok: clamped to ${CW}x$CH" || { echo "  FAIL: not clamped to ${CW}x$CH"; RC=1; }
check "the window" "$(looked width)x$(looked height)" "${CW}x$CH"
check "saved size after the restore" "$(saved width)x$(saved height)" "2900x1600"
tile; untile
check "the window after a tile and back" "$(looked tiled)" "false"
check "saved size after a tile and back" "$(saved width)x$(saved height)" "2900x1600"
quit

echo "== the same, restored maximized and then un-maximized"
printf '{"width":2900,"height":1600,"maximized":true}' > "$SIZEFILE"
launch 5 browser
clean | grep -q "restoring the window size width=$CW height=$CH maximize=true" \
  && echo "  ok: clamped and maximized" || { echo "  FAIL: not clamped and maximized"; RC=1; }
unmaximize
echo "  (the compositor un-maximized it to $(looked width)x$(looked height))"
check "saved after un-maximizing" "$(saved width)x$(saved height) $(saved maximized)" "2900x1600 false"
quit

echo "== no run took the compositor's states for noise"
if grep -l "states mean nothing" "$WORK"/app*.log >/dev/null 2>&1; then
  echo "  FAIL: an honest compositor was called noise"; RC=1
else echo "  ok: never"; fi
exit $RC
