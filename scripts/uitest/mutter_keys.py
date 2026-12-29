#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Press keys inside a headless mutter, through its own remote-desktop API.

    mutter_keys.py super+Up alt+F8 Right Return sleep:1.5

Only for `geometry-honest.sh`, which runs mutter headless on a private D-Bus:
`org.gnome.Mutter.RemoteDesktop` on that bus belongs to that mutter, so these
keys reach a compositor with no screen and no seat, never the desktop the
script was started from. It refuses to run without that bus, as a guard.

Keyboard only, because a key needs no idea where the window is. A pointer
would — and absolute pointer motion in this API needs a screencast stream,
which would mean a PipeWire node on the user's own graph.
"""
import os
import sys
import time

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib  # noqa: E402

KEYSYM = {
    "super": 0xFFEB, "alt": 0xFFE9, "ctrl": 0xFFE3, "shift": 0xFFE1,
    "Up": 0xFF52, "Down": 0xFF54, "Left": 0xFF51, "Right": 0xFF53,
    "Return": 0xFF0D, "Escape": 0xFF1B, "Tab": 0xFF09, "F8": 0xFFC5,
}
SESSION = "org.gnome.Mutter.RemoteDesktop.Session"

if os.environ.get("OWLERY_HONEST_INNER") != "1":
    sys.exit("mutter_keys.py: only runs inside geometry-honest.sh's private bus")

bus = Gio.bus_get_sync(Gio.BusType.SESSION)


def call(path, iface, method, args=None, reply=None):
    return bus.call_sync(
        "org.gnome.Mutter.RemoteDesktop", path, iface, method, args,
        GLib.VariantType(reply) if reply else None,
        Gio.DBusCallFlags.NONE, 5000, None)


session = call("/org/gnome/Mutter/RemoteDesktop", "org.gnome.Mutter.RemoteDesktop",
               "CreateSession", None, "(o)").unpack()[0]
call(session, SESSION, "Start")
try:
    for combo in sys.argv[1:]:
        if combo.startswith("sleep:"):
            time.sleep(float(combo[6:]))
            continue
        syms = [KEYSYM.get(p) or ord(p) for p in combo.split("+")]
        for s in syms:
            call(session, SESSION, "NotifyKeyboardKeysym", GLib.Variant("(ub)", (s, True)))
            time.sleep(0.03)
        for s in reversed(syms):
            call(session, SESSION, "NotifyKeyboardKeysym", GLib.Variant("(ub)", (s, False)))
            time.sleep(0.03)
        time.sleep(0.25)
finally:
    call(session, SESSION, "Stop")
