# SPDX-License-Identifier: GPL-3.0-or-later

"""A real pointer drag from one point to another, on both axes.

`drag_gesture.py` travels along x only, because a pane is beside a pane. A tab
is *above* the panes, so dropping on one needs motion in y as well — and it
needs to hover before it lets go, because the strip switches to a tab after
350 ms under a drag and the drop then lands on the button of the tab that is
now current. `HOVER` (seconds, default 0.7) is that wait; set it below 0.35 to
drop without switching.

Placement comes from the compositor and motion from the virtual device, for
the reasons `drag_gesture.py` gives.
"""
import os, subprocess, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from vmouse import VMouse, pos, warp

SHOTS = os.environ.get("OWLERY_UITEST_SHOTS", "/tmp/owlery-uitest/shots")
sx, sy, dx, dy, geo = (int(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3]),
                       int(sys.argv[4]), sys.argv[5])
tag = sys.argv[6] if len(sys.argv) > 6 else "t"
hover = float(os.environ.get("HOVER", "0.7"))


def shot(name):
    subprocess.run(["grim", "-g", geo, f"{SHOTS}/{name}.png"], check=False)


with VMouse() as m:
    # One click first, so the drag carries a selection rather than starting a
    # rubber band on an unselected row.
    warp(sx, sy)
    m.button(True); time.sleep(0.08); m.button(False)
    time.sleep(0.5)
    warp(sx, sy)
    m.button(True)
    time.sleep(0.15)
    # GTK starts a drag only once motion while held passes its threshold.
    for _ in range(8):
        m.rel(0, -3); time.sleep(0.02)
    time.sleep(0.2)
    for _ in range(400):
        x, y = pos()
        ex, ey = dx - x, dy - y
        if abs(ex) <= 6 and abs(ey) <= 6:
            break
        m.rel(max(-12, min(12, ex)), max(-12, min(12, ey)))
        time.sleep(0.008)
    time.sleep(hover)
    shot(f"{tag}1-hovering")
    print(f"hovering at {pos()} (wanted {dx},{dy})")
    m.button(False)
    time.sleep(1.0)
    shot(f"{tag}2-dropped")
    print("released")
