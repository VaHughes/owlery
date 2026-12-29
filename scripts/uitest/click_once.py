# SPDX-License-Identifier: GPL-3.0-or-later

"""One click at a point, and a screenshot of what it did.

usage: click_once.py X Y GEO [SHOT_NAME] [left|right]
"""
import os, subprocess, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from vmouse import VMouse, warp, BTN_LEFT, BTN_RIGHT

SHOTS = os.environ.get("OWLERY_UITEST_SHOTS", "/tmp/owlery-uitest/shots")
x, y, geo = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
name = sys.argv[4] if len(sys.argv) > 4 else "c1-clicked"
which = BTN_RIGHT if len(sys.argv) > 5 and sys.argv[5] == "right" else BTN_LEFT
with VMouse() as m:
    print(f"clicking {warp(x, y)}{' (right)' if which == BTN_RIGHT else ''}")
    m.button(True, which); time.sleep(0.08); m.button(False, which)
    time.sleep(1.0)
    subprocess.run(["grim", "-g", geo, f"{SHOTS}/{name}.png"], check=False)
