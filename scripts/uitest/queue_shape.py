#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Where the queue divider is, and how much of the panel the job list got.

Reads a screenshot of the window, in image pixels — which are the window's
logical pixels times the monitor's scale, so the caller converts.

Three colours do all the work, and they are the palette's own: the split's
handle is `bg_window`, a job row is `bg_pane`, and everything around both is
`bg_chrome`. A scanline is whichever of those it mostly is. That makes the
handle a band of `bg_window` across the whole card (the only one below the
panes) and the job list the run of `bg_pane` bands beneath it.

`extent` is the distance from the top of the first job row to the bottom of the
last one that is on screen — which is what the divider is supposed to change,
and what stayed at 80 logical pixels for as long as the panel's scroller did
not expand.

Usage: queue_shape.py <shot.png> [footer-allowance]
Prints: divider=<y> rows=<n> extent=<px> first=<y> last=<y>
"""
import sys
from PIL import Image

PANE, CHROME, WINDOW = (32, 29, 27), (38, 35, 32), (26, 24, 23)
DARK = (PANE, CHROME, WINDOW)
# The same three in the light theme, in the same order.
LIGHT = ((255, 255, 255), (242, 238, 232), (250, 247, 242))


def distance(a, b):
    return sum(abs(x - y) for x, y in zip(a, b))


def shape(path, footer=105):
    im = Image.open(path).convert("RGB")
    width, height = im.size
    px = im.load()
    xs = list(range(40, width - 40, 8))
    # Whichever palette the desktop asked for. Decided from the pixels rather
    # than from a setting, because the screenshot is the only thing here that
    # knows which theme was in force.
    pane, chrome, window = DARK
    corner = px[width // 2, height // 4]
    if distance(corner, LIGHT[0]) < distance(corner, DARK[0]):
        pane, chrome, window = LIGHT

    def mostly(y, target, others):
        n = sum(1 for x in xs
                if all(distance(px[x, y], target) <= distance(px[x, y], o) for o in others))
        return n > 0.75 * len(xs)

    # The handle is the one band across the whole card that is neither a pane
    # nor the chrome around it — `bg_window`, six pixels of it. It is matched by
    # being *unlike both* rather than by being `bg_window`, because the pointer
    # that just dragged it leaves it hovered, and a hovered handle is painted in
    # the accent colour. A drag then photographed itself out of its own measure.
    # A thin band that is neither pane nor chrome *across nearly the whole
    # card*. The median alone let the first odd band win, and since the sidebar
    # started folded (2026-10-04) a selected row in the remote pane spans more
    # than half the scanline, so its focus outline was taken for the handle and
    # the drag pressed on a file row (2026-10-31). Width, not colour, is what
    # tells them apart: the handle crosses both panes, and it may be painted
    # either `bg_window` or, still hovered after a drag, the accent.
    runs, start, inside = [], 0, False
    for y in range(int(height * 0.25), height - 150):
        median = sorted(px[x, y] for x in xs)[len(xs) // 2]
        odd = distance(median, pane) > 12 and distance(median, chrome) > 12
        if odd and not inside:
            start = y
        if inside and not odd:
            m = (start + y - 1) // 2
            across = sum(1 for x in xs
                         if distance(px[x, m], pane) > 12 and distance(px[x, m], chrome) > 12)
            if 3 <= y - start <= 14 and across >= 0.85 * len(xs):
                runs.append((start, y - 1))
        inside = odd
    if not runs:
        raise SystemExit(f"{path}: no split handle found — is this a browser window?")
    # The topmost one. Below the handle every finished job row draws a green
    # progress bar the same shape as it, so counting from the bottom finds the
    # queue rather than the split; above it a selected file row is gold but only
    # ever half the width, which the median across the card ignores.
    divider = runs[0]

    bands, start, inside = [], 0, False
    for y in range(divider[1] + 1, height - footer):
        row = mostly(y, pane, (chrome, window))
        if row and not inside:
            start = y
        if inside and not row and y - start >= 8:
            bands.append((start, y - 1))
        inside = row
    if inside and height - footer - start >= 8:
        bands.append((start, height - footer - 1))
    first = bands[0][0] if bands else divider[1]
    last = bands[-1][1] if bands else divider[1]
    return divider[0], len(bands), last - first, first, last


if __name__ == "__main__":
    allowance = int(sys.argv[2]) if len(sys.argv) > 2 else 105
    d, rows, extent, first, last = shape(sys.argv[1], allowance)
    print(f"divider={d} rows={rows} extent={extent} first={first} last={last}")
