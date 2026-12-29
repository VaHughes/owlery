#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Regenerate the local SFTP, FTP and FTPS servers the tests use.
#
# Runs a user-space sshd on 127.0.0.1:2222 with its own host key, client key and
# ssh_config. Nothing here touches ~/.ssh — the tests prove ssh_config handling
# using a dedicated config passed with -F, which is the same code path in ssh(1).
#
# Generated artefacts (keys, known_hosts, logs, sandbox) are gitignored.
set -euo pipefail
RIG="$(cd "$(dirname "$0")" && pwd)"
cd "$RIG"

[[ -f hostkey  ]] || ssh-keygen -q -t ed25519 -f hostkey  -N '' -C 'owlery-spike-host'
[[ -f id_spike ]] || ssh-keygen -q -t ed25519 -f id_spike -N '' -C 'owlery-spike-client'
cp id_spike.pub authorized_keys
chmod 600 authorized_keys id_spike hostkey

# `ls` exits non-zero when any candidate is missing, and under `set -euo pipefail`
# that killed the script even though a later candidate existed. Tolerate the misses.
SFTP_SERVER=$(ls /usr/lib/ssh/sftp-server /usr/libexec/openssh/sftp-server \
                 /usr/lib/openssh/sftp-server 2>/dev/null | head -1 || true)
if [[ -z $SFTP_SERVER ]]; then
  echo "no sftp-server binary found — is openssh installed?" >&2
  exit 1
fi

cat > sshd_config <<CFG
Port 2222
ListenAddress 127.0.0.1
HostKey $RIG/hostkey
AuthorizedKeysFile $RIG/authorized_keys
PidFile $RIG/sshd.pid
StrictModes no
PasswordAuthentication no
KbdInteractiveAuthentication no
PubkeyAuthentication yes
UsePAM no
Subsystem sftp $SFTP_SERVER
LogLevel INFO

# The integration tests run in parallel and each ProxyJump case opens two
# connections, which trips sshd's default MaxStartups (10:30:100) and shows up as
# random "could not connect" failures that look like transport bugs.
MaxStartups 100:30:200
MaxSessions 50

# OpenSSH 9.8+ penalises source IPs that connect without authenticating. The
# tests' own liveness probe does exactly that, so the harness got itself banned
# and the resulting failures looked like transport bugs. This is a throwaway rig
# on loopback; the anti-abuse machinery has nothing to protect here.
PerSourcePenalties no
CFG

cat > ssh_config <<CFG
Host spike-direct
    HostName 127.0.0.1
    Port 2222
    User $USER
    IdentityFile $RIG/id_spike
    IdentitiesOnly yes
    UserKnownHostsFile $RIG/known_hosts
    StrictHostKeyChecking accept-new

Host spike-behind-jump
    HostName 127.0.0.1
    Port 2222
    User $USER
    IdentityFile $RIG/id_spike
    IdentitiesOnly yes
    UserKnownHostsFile $RIG/known_hosts
    StrictHostKeyChecking accept-new
    ProxyJump spike-direct
CFG

mkdir -p sandbox/releases/{assets,uploads}
printf 'x%.0s' $(seq 1 4096)    > sandbox/releases/index.html
printf 'y%.0s' $(seq 1 2400000) > sandbox/releases/app.js
echo hi > sandbox/releases/.env

pkill -f "sshd -f $RIG/sshd_config" 2>/dev/null || true
/usr/bin/sshd -f "$RIG/sshd_config" -D -e > sshd.log 2>&1 &
sleep 1
ssh -F ssh_config -o BatchMode=yes spike-direct true && echo "rig up on 127.0.0.1:2222"

# --------------------------------------------------------------- FTP + FTPS --
#
# FTP/FTPS is a legacy checkbox, and a legacy protocol proved
# against a mock is a legacy protocol nobody has actually spoken. `spike/rig`
# therefore also runs a real FTP server: pyftpdlib, which implements the parts
# the transport leans on — MLSD (RFC 3659), REST, APPE and explicit FTPS
# (AUTH TLS, RFC 4217) — on 127.0.0.1:2121 in the clear and 127.0.0.1:2122
# under TLS. Two ports rather than one server that will do either, because
# "the plain arm works" and "the TLS arm works" are two claims and a server
# that silently accepted an un-upgraded connection on the FTPS port would let
# the second one pass while being false.
#
# It lives in a venv *inside the rig* — no root, nothing installed on the
# system, and `rm -rf spike/rig/ftpenv` undoes all of it. A distro FTP daemon
# would have been the other option and needs root, a system package and a
# system service, which is three things a `git clone` cannot assume.
#
# Everything below is best effort. A machine with no python or no network still
# gets a working SFTP rig, because the FTP tests skip themselves exactly the way
# every other rig test does — the failure mode we are avoiding is a setup script
# that refuses to produce the rig it *can* produce.
ftp_rig() {
  command -v python3 >/dev/null || { echo "no python3" >&2; return 1; }
  if [[ ! -x ftpenv/bin/python ]]; then
    python3 -m venv ftpenv >/dev/null || return 1
    # pyopenssl is not optional: pyftpdlib's TLS_FTPHandler is imported only
    # when it is present, and without it the FTPS port would come up speaking
    # plain FTP — a rig that quietly proved the wrong thing.
    ftpenv/bin/pip install --quiet --disable-pip-version-check pyftpdlib pyopenssl || return 1
  fi

  # A self-signed certificate for 127.0.0.1, pinned by the tests rather than
  # trusted globally. `-addext subjectAltName` because OpenSSL has verified the
  # SAN and not the CN for years, so a cert without one fails hostname
  # verification with an error that reads like a client bug.
  if [[ ! -f ftps.crt || ! -f ftps.pem ]]; then
    openssl req -x509 -newkey rsa:2048 -nodes -days 3650 \
      -keyout ftps.key -out ftps.crt \
      -subj "/CN=127.0.0.1" \
      -addext "subjectAltName=IP:127.0.0.1,DNS:localhost" >/dev/null 2>&1 || return 1
    # pyftpdlib wants key and certificate in one file; the tests want the
    # certificate alone, because handing a test suite a private key it has no
    # use for is how one ends up committed.
    cat ftps.key ftps.crt > ftps.pem
    chmod 600 ftps.key ftps.pem
  fi

  # Rooted at sandbox/, not sandbox/releases/: `tests/rig.rs` asserts the exact
  # contents of the SFTP sandbox root, so the FTP fixtures get their own subtree
  # and the two suites cannot write into each other's assertions.
  mkdir -p sandbox/ftp/{assets,uploads}
  printf 'x%.0s' $(seq 1 4096)    > sandbox/ftp/index.html
  printf 'y%.0s' $(seq 1 2400000) > sandbox/ftp/app.js
  echo hi > sandbox/ftp/.env

  cat > ftpd.py <<'PY'
#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""One pyftpdlib server, plain or FTPS, for the Owlery transport tests.

Invoked as `ftpd.py {plain|tls} PORT` by setup.sh. Generated: edit setup.sh.
"""
import os
import sys

from pyftpdlib.authorizers import DummyAuthorizer
from pyftpdlib.handlers import FTPHandler
from pyftpdlib.servers import FTPServer

RIG = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.join(RIG, "sandbox")

mode, port = sys.argv[1], int(sys.argv[2])

authorizer = DummyAuthorizer()
# perm covers everything the Transport trait can ask for: list, retrieve,
# store, append (the resume path), delete, rename, mkdir, rmdir, MFMT.
authorizer.add_user("owlery", "owlery", ROOT, perm="elradfmwMT")

if mode == "tls":
    from pyftpdlib.handlers import TLS_FTPHandler

    handler = TLS_FTPHandler
    handler.certfile = os.path.join(RIG, "ftps.pem")
    # Required, both channels. An FTPS test that passes against a server willing
    # to answer in the clear has proved nothing about the TLS arm.
    handler.tls_control_required = True
    handler.tls_data_required = True
else:
    handler = FTPHandler

handler.authorizer = authorizer
# A fixed, small passive range. The default is "any ephemeral port", which is
# fine on loopback right up until something else is listening on the one the
# server picked.
handler.passive_ports = range(60000 + (port % 100) * 10, 60010 + (port % 100) * 10)
handler.masquerade_address = "127.0.0.1"

FTPServer(("127.0.0.1", port), handler).serve_forever()
PY

  # Matched by *port*, not by path. The shared resource is 127.0.0.1:2121 and
  # :2122, so a server started from another checkout is exactly the one that has
  # to go — a path-scoped pattern leaves it running, the new server fails to
  # bind, and the liveness probe below then passes against somebody else's
  # sandbox. (The sshd above has the same shape of problem and the same single
  # port.)
  pkill -f "ftpd.py plain 2121" 2>/dev/null || true
  pkill -f "ftpd.py tls 2122"   2>/dev/null || true
  ftpenv/bin/python "$RIG/ftpd.py" plain 2121 > ftpd-plain.log 2>&1 &
  ftpenv/bin/python "$RIG/ftpd.py" tls   2122 > ftpd-tls.log   2>&1 &
  sleep 1
  # Prove both ports actually answer, rather than announcing a rig that died in
  # its first second and leaving thirty tests to skip with no explanation.
  for p in 2121 2122; do
    ftpenv/bin/python - "$p" <<'PY' || return 1
import socket, sys
with socket.create_connection(("127.0.0.1", int(sys.argv[1])), timeout=2) as s:
    banner = s.recv(64)
assert banner.startswith(b"220"), banner
PY
  done
  echo "ftp rig up on 127.0.0.1:2121 (plain) and 127.0.0.1:2122 (ftps)"
}

ftp_rig || echo "ftp rig NOT up — the FTP tests will skip. See above for why." >&2
