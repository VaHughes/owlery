# SPDX-License-Identifier: GPL-3.0-or-later
"""A local OpenSSH server that unlinks 'old' but reports failure for it."""

import struct
import subprocess
import sys


def read_packet(stream):
    header = stream.read(4)
    return stream.read(int.from_bytes(header, "big")) if header else None


def send_packet(stream, packet):
    stream.write(struct.pack(">I", len(packet)) + packet)
    stream.flush()


# One request at a time. No network, credentials or external SSH config.
with subprocess.Popen([sys.argv[1]], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as server:
    while request := read_packet(sys.stdin.buffer):
        send_packet(server.stdin, request)
        reply = read_packet(server.stdout)
        # SSH_FXP_REMOVE, request id, path. Change only the successful
        # SSH_FXP_STATUS for the original name to SSH_FX_FAILURE.
        if request[0] == 13 and request[5:] == b"\x00\x00\x00\x03old":
            assert reply[0] == 101 and reply[5:9] == bytes(4)
            reply = reply[:5] + struct.pack(">I", 4) + reply[9:]
        send_packet(sys.stdout.buffer, reply)
