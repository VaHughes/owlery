# SPDX-License-Identifier: GPL-3.0-or-later
"""Loopback server for the daemon's failed FTP overwrite and retry test."""

import logging
import os
import select
import sys
import time
from pathlib import Path

from pyftpdlib.authorizers import DummyAuthorizer
from pyftpdlib.filesystems import AbstractedFS
from pyftpdlib.handlers import FTPHandler
from pyftpdlib.log import config_logging
from pyftpdlib.servers import FTPServer

root, trace = map(Path, sys.argv[1:3])
case = sys.argv[3]


class FailFirstCommit(AbstractedFS):
    # The daemon reconnects after the failure. Count across connections.
    refusals = 0
    staged = False
    commits = 0

    def listdir(self, path):
        names = super().listdir(path)
        if case in ("hidden", "conflicting"):
            return [name for name in names if name != "notes.bin"]
        return names

    def rename(self, src, dst):
        if Path(dst).name.startswith(".owlery-upload-"):
            FailFirstCommit.staged = True
            if case in ("edited", "appeared"):
                # A second writer changed the name before our last operation.
                (root / "notes.bin").write_bytes(b"external\x00bytes\xff")
            if case == "unretained":
                # Same size, same second. MLST's unique fact changed.
                other = root / "other"
                other.write_bytes(b"external\x00bytes\xff")
                when = (root / "notes.bin").stat().st_mtime_ns
                os.utime(other, ns=(when, when))
                other.replace(root / "notes.bin")
        if Path(dst) == root / "notes.bin":
            with trace.open("a") as log:
                print("present" if Path(dst).exists() else "absent", file=log)
            if case in ("keep", "remove") and not FailFirstCommit.refusals:
                FailFirstCommit.refusals += 1
                if case == "remove":
                    # A server may itself lose the original during a replace.
                    Path(dst).unlink()
                raise PermissionError(13, "fixture refused RNTO")
        result = super().rename(src, dst)
        if case == "different-upload-move" and Path(dst) == root / "notes.bin":
            # A successful reply and an equal length do not establish that
            # the server copy contains the bytes we sent.
            Path(dst).write_bytes(b"?" * Path(dst).stat().st_size)
        return result


class FixtureHandler(FTPHandler):
    seen_size = False
    drop_reply = False
    reads = 0

    def wait_for_test(self, marker=trace):
        marker.touch()
        deadline = time.monotonic() + 10
        while not marker.with_suffix(".release").exists():
            if time.monotonic() > deadline:
                self.respond("451 Timed out waiting for test")
                return False
            time.sleep(.002)
        return True

    def ftp_CWD(self, path):
        if case == "pause-mkdir" or (case == "pause-cleanup" and FailFirstCommit.staged):
            if not self.wait_for_test():
                return
        super().ftp_CWD(path)

    def ftp_RETR(self, path):
        if case in ("grew", "pause-snapshot") and Path(path) == root / "notes.bin":
            trace.touch()
        if case == "interrupt-download" and not trace.exists():
            self.wait_for_test()
            self.close()
            return
        comparing = case == "crash-comparison" and trace.exists()
        checking = case in ("restart-verifying-move", "changed-verifying-move", "changed-snapshot-delete")
        if (checking or comparing) and Path(path) == root / "notes.bin":
            self.reads += 1
            if comparing or self.reads == (1 if case.endswith("-delete") else 2):
                if case.startswith("changed-"):
                    # Return a good read of the old file through EOF. The
                    # pathname now belongs to a different file.
                    original = Path(path).read_bytes()
                    Path(path).write_bytes(b"new owner")
                    self.push_dtp_data(original, cmd="RETR")
                    return
                # Stop during the second read, once some private bytes have
                # arrived. A crash must not strand that data in a temp file.
                handler = self

                class PartialRead:
                    first = True

                    def more(self):
                        if self.first:
                            self.first = False
                            return Path(path).read_bytes()[:8]
                        time.sleep(.2)
                        handler.wait_for_test(trace.with_suffix(".checking") if comparing else trace)
                        return b""

                self.push_dtp_data(PartialRead(), isproducer=True, cmd="RETR")
                return
        super().ftp_RETR(path)

    def ftp_STOR(self, path, mode="w"):
        if case in ("interrupt-upload", "interrupt-add", "interrupt-unretained") and not trace.exists():
            self.wait_for_test()
            self.close()
            return
        super().ftp_STOR(path, mode)

    def ftp_DELE(self, path):
        if case in ("lost-delete", "restart-delete", "lost-move", "restart-move") and Path(path) == root / "notes.bin" and not trace.exists():
            self.fs.remove(path)
            # A new file takes the same name before the first reply arrives.
            Path(path).write_bytes(b"new owner")
            trace.touch()
            if case.startswith("restart-"):
                self.wait_for_test()
            self.close()
            return
        super().ftp_DELE(path)

    def ftp_RNTO(self, path):
        if case.startswith("twice-") and Path(path).name.startswith(".owlery-upload-"):
            FailFirstCommit.commits += 1
            n = FailFirstCommit.commits
            if n == 1 or (n == 2 and case == "twice-stage"):
                self.wait_for_test(root.parent / f"pause-{n}")
        if case == "lost-upload" and Path(path) == root / "notes.bin" and not trace.exists():
            self.drop_reply = True
        super().ftp_RNTO(path)

    def respond(self, message, *args, **kwargs):
        if self.drop_reply and message.startswith("250"):
            self.drop_reply = False
            self.close()
            return
        super().respond(message, *args, **kwargs)

    def ftp_MLST(self, path):
        if case == "conflicting" and Path(path) == root / "notes.bin":
            self.respond("550 File hidden")
            return
        super().ftp_MLST(path)

    def ftp_SIZE(self, path):
        if Path(path) == root / "notes.bin":
            if case == "grew" and not self.seen_size:
                self.seen_size = True
                size = Path(path).stat().st_size
                Path(path).write_bytes(b"b" * 2_000_000)
                self.respond(f"213 {size}")
                return
            if case == "twice-check" and FailFirstCommit.commits == 2:
                self.wait_for_test(root.parent / "pause-2")
            if case == "unreadable":
                self.respond("451 Size unavailable")
                return
            if case == "conflicting":
                # The first direct probe sees the existing destination.
                # Subsequent probes and listings are incomplete.
                if self.seen_size:
                    self.respond("550 File hidden")
                    return
                self.seen_size = True
            if case in ("pause-lookup", "pause-delete") or (case == "pause-replace" and FailFirstCommit.staged):
                if not self.wait_for_test():
                    return
                if case == "pause-lookup":
                    self.respond("451 Size unavailable")
                    return
        super().ftp_SIZE(path)


config_logging(level=logging.WARNING)
authorizer = DummyAuthorizer()
authorizer.add_user("owlery", "owlery", str(root), perm="elradfmwMT")
FixtureHandler.authorizer = authorizer
FixtureHandler.abstracted_fs = FailFirstCommit
server = FTPServer(("127.0.0.1", 0), FixtureHandler)
print(server.socket.getsockname()[1], flush=True)
# The Rust harness closes stdin when finished, including on early exit.
try:
    while not select.select([sys.stdin], [], [], 0)[0]:
        server.serve_forever(timeout=0.1, blocking=False)
finally:
    server.close_all()
