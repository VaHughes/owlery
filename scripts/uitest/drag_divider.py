# SPDX-License-Identifier: GPL-3.0-or-later

"""Drag the queue divider up or down with a real pointer, and say where it went.

A `GtkPaned` handle is not a drop target and not a row: it moves only while a
button is held and the pointer is really travelling, which is the one thing a
key press cannot imitate. Placement comes from the compositor and motion from
the virtual device, for the reasons `drag_gesture.py` gives.

Usage: drag_divider.py <x> <y> <dy> <geometry> [tag]  — dy negative drags the
handle up, which is what makes the queue taller.
"""
import os, subprocess, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from vmouse import VMouse, pos, warp

SHOTS = os.environ.get("OWLERY_UITEST_SHOTS", "/tmp/owlery-uitest/shots")
x, y, dy, geo = int(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3]), sys.argv[4]
tag = sys.argv[5] if len(sys.argv) > 5 else "d"


def shot(name):
    subprocess.run(["grim", "-g", geo, f"{SHOTS}/{name}.png"], check=False)


with VMouse() as m:
    warp(x, y)
    time.sleep(0.3)
    m.button(True)
    time.sleep(0.2)
    target = y + dy
    step = 4 if dy > 0 else -4
    for _ in range(400):
        _cx, cy = pos()
        if abs(cy - target) <= 4:
            break
        m.rel(0, step)
        time.sleep(0.01)
    time.sleep(0.4)
    landed = pos()
    shot(f"{tag}-held")
    m.button(False)
    time.sleep(0.4)
    # Off the handle before anything is photographed. `separator:hover` paints
    # the handle in the accent colour, so a pointer left where it finished turns
    # the one band a screenshot is read by into a different colour entirely —
    # which reads, to anything measuring, as a window with no split in it.
    warp(x, max(0, y - 250))
    time.sleep(0.5)
    shot(f"{tag}-released")
    print(f"handle dragged from {x},{y} to {landed} (wanted {x},{target})")
