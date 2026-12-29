# SPDX-License-Identifier: GPL-3.0-or-later

"""Perform a real pointer drag between the panes, and say what it did.

Placement comes from the compositor (exact) and motion from a virtual uinput
device (real events, which a drag needs). Splitting it that way is what made
this reliable: the earlier version chased coordinates with relative deltas and
landed up to 140px out, which put the click in the empty space below the last
row — indistinguishable, from the outside, from drag-and-drop not working.
"""
import datetime, os, subprocess, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from vmouse import VMouse, pos, travel, warp

SHOTS = os.environ.get("OWLERY_UITEST_SHOTS", "/tmp/owlery-uitest/shots")

def stamp(msg):
    print(f"{datetime.datetime.now(datetime.UTC):%H:%M:%S.%f} {msg}")

def shot(geo, name):
    subprocess.run(["grim", "-g", geo, f"{SHOTS}/{name}.png"], check=False)

sx, sy, dx, dy, geo = (int(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3]),
                       int(sys.argv[4]), sys.argv[5])
tag = sys.argv[6] if len(sys.argv) > 6 else "d"
extend = "single" not in sys.argv

with VMouse() as m:
    stamp(f"warped to {warp(sx, sy)} (asked {sx},{sy})")
    m.button(True); time.sleep(0.08); m.button(False)
    time.sleep(0.5)
    # Extend to a second row, so the drag carries more than one file and its
    # icon has to summarise rather than name.
    if extend:
        subprocess.run(["wtype", "-M", "shift", "-k", "Down", "-m", "shift"], check=False)
        time.sleep(0.4)
    shot(geo, f"{tag}1-clicked")
    stamp("clicked" + (", extended by one" if extend else ""))

    warp(sx, sy)
    m.button(True)
    time.sleep(0.15)
    # GTK starts a drag only once motion while held passes its threshold, so the
    # first nudges are deliberate; after that it is ordinary travel.
    step = 1 if dx > sx else -1
    for _ in range(8):
        m.rel(5 * step, 0); time.sleep(0.02)
    time.sleep(0.2)
    travel(m, step, dx)
    time.sleep(0.5)
    shot(geo, f"{tag}2-dragging")
    stamp(f"dragged to {pos()} (wanted x past {dx})")
    m.button(False)
    time.sleep(1.2)
    shot(geo, f"{tag}3-dropped")
    stamp("released")
