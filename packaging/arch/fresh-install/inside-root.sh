#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Runs as root inside the booted fresh container (see run.sh). Sets up a remote
# server and a user who has just installed Owlery, runs that user's checks, then
# removes the package and looks at what is left.
set -uo pipefail
pass() { echo "PASS: $*"; }
fail() { echo "FAIL: $*"; }
note() { echo "NOTE: $*"; }

# --- the "remote server": this container's own sshd, two accounts ------------
useradd -m tester
useradd -m remote          # key authentication
useradd -m remotepw        # password only
echo 'remotepw:correct horse battery' | chpasswd
install -d -m 1777 /srv/drop
ssh-keygen -A >/dev/null
systemctl start sshd || fail "sshd would not start"

install -d -m 700 -o tester -g tester /home/tester/.ssh
runuser -u tester -- ssh-keygen -q -t ed25519 -N '' -f /home/tester/.ssh/id_ed25519
install -d -m 700 -o remote -g remote /home/remote/.ssh
install -m 600 -o remote -g remote /home/tester/.ssh/id_ed25519.pub /home/remote/.ssh/authorized_keys
runuser -u tester -- bash -c 'ssh-keyscan -H 127.0.0.1 > ~/.ssh/known_hosts 2>/dev/null'
cat > /home/tester/.ssh/config <<'EOF'
Host fresh
    HostName 127.0.0.1
    User remote
    IdentityFile ~/.ssh/id_ed25519
    IdentitiesOnly yes

Host fresh-pw
    HostName 127.0.0.1
    User remotepw
    PubkeyAuthentication no
    PreferredAuthentications password
EOF
chown tester: /home/tester/.ssh/config; chmod 600 /home/tester/.ssh/config

# --- the user: a login that lasts, with its own manager and session bus ------
loginctl enable-linger tester
uid=$(id -u tester)
for _ in $(seq 1 100); do [ -S "/run/user/$uid/bus" ] && break; sleep 0.1; done
[ -S "/run/user/$uid/bus" ] || fail "tester has no session bus"

install -m755 -o tester /root/inside-user.sh /home/tester/inside-user.sh
runuser -l tester -c "XDG_RUNTIME_DIR=/run/user/$uid DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$uid/bus /home/tester/inside-user.sh" || fail "user checks stopped early"
cp /home/tester/*.log /root/ 2>/dev/null

# --- uninstall ----------------------------------------------------------------
echo
echo "-- uninstall"
as_tester() { runuser -l tester -c "XDG_RUNTIME_DIR=/run/user/$uid DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$uid/bus $*"; }
before=$(as_tester "systemctl --user is-active owlery-daemon")
pacman -Ql owlery | awk '{print $2}' | grep -v '/$' > /root/owned.txt
if pacman -R --noconfirm owlery > /root/uninstall.log 2>&1; then pass "pacman -R owlery succeeded"; else fail "pacman -R owlery failed"; fi
left=0
while read -r f; do [ -e "$f" ] && { echo "   still present: $f"; left=$((left + 1)); }; done < /root/owned.txt
[ "$left" = 0 ] && pass "every packaged file is gone ($(wc -l < /root/owned.txt) files)" || fail "$left packaged files survived removal"
after=$(as_tester "systemctl --user is-active owlery-daemon")
note "the daemon was '$before' before removal and is '$after' after it (a running daemon keeps running from its deleted binary until it is stopped or the user logs out)"
as_tester "systemctl --user daemon-reload; systemctl --user stop owlery-daemon" >/dev/null 2>&1
if as_tester "busctl --user call io.owlery.Daemon /io/owlery/Daemon io.owlery.Queue1 Pending" >/dev/null 2>&1; then
  fail "the bus still activates a daemon after removal"
else
  pass "after removal and a stop, nothing answers io.owlery.Daemon"
fi
note "left in the user's home, by design (never removed by a package): $(cd /home/tester && find .config/owlery .local/state/owlery -maxdepth 1 2>/dev/null | tr '\n' ' ')"
