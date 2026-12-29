# SPDX-License-Identifier: GPL-3.0-or-later

"""Read the running window's widget tree over AT-SPI, for a script to assert on.

A screenshot says what a widget looks like; this says what it *is* — whether a
button is sensitive, what a menu actually contains, which rows are selected.
GTK 4 ships an AT-SPI backend, so the same tree a screen reader walks is here
for nothing, and a menu that grew a wrong item fails a string comparison instead
of waiting for someone to squint at a PNG.

One process per question, on purpose: libatspi caches what it has read, and a
cache that outlives the widget it describes is the stale answer this exists to
avoid. Every subcommand prints plain lines a shell can read, exits 0 on an
answer and 2 when there was nothing to answer about, and prints what it *did*
find on stderr when it fails, because "not found" with no context costs a run.

Coordinates. GTK reports extents relative to the window's own surface (it warns
that screen coordinates are unsupported on Wayland, and they are). So every
point printed here is **window-relative logical pixels**, and the caller adds
the window's origin from `hyprctl clients -j`. `root` prints the root's extents
so a script can check they agree with the compositor's size before trusting any
of them. A popover is its own surface, so its contents are reported relative to
the popover, and `menu` prints where it believes the popover is — see there.

Usage (the app is found by its process id, from $OWLERY_PID):
  atspi_probe.py root [TITLE]           x y w h of the toplevel (TITLE: a dialog)
  atspi_probe.py buttons LABEL [TITLE]  cx cy sensitive description, one per button
  atspi_probe.py row TEXT               cx cy selected  of the list row showing TEXT
  atspi_probe.py rows TEXT              name<TAB>selected for every row of that list
  atspi_probe.py below TEXT             cx cy  of empty space in the list holding TEXT
  atspi_probe.py check TEXT TITLE       cx cy  of a named checkbox on a dialog
  atspi_probe.py focus TITLE            label of the keyboard-focused control
  atspi_probe.py label TEXT             exit 0 if a showing label reads exactly TEXT
  atspi_probe.py menu [CLICK_X CLICK_Y] the open context menu: one label per line,
                                        then "@ label<TAB>cx cy" window-relative points
  atspi_probe.py menu-gone              exit 0 once no context menu is open (3 s at most)
"""
import os
import sys
import time

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi  # noqa: E402

WINDOW = Atspi.CoordType.WINDOW
PARENT = Atspi.CoordType.PARENT
SHOWING = Atspi.StateType.SHOWING
SELECTED = Atspi.StateType.SELECTED
SENSITIVE = Atspi.StateType.SENSITIVE

# The roles GTK gives a `GtkPopover`. DIALOG is what GTK 4 uses today; the
# others are here so that a GTK that changes its mind fails with a printed role
# rather than with "no menu", which would read as the menu not opening.
# GTK 4 names a `GtkButton`'s role "button"; older toolkits said "push button".
BUTTON_ROLES = {"button", "push button"}

MENU_ROLES = {"dialog", "menu", "popup menu", "tool tip"}

# Where the popover's first child sits inside the popover surface when the
# extents cannot say. GTK's default theme pads popover contents; this is only
# used on the fallback path, and the path taken is always printed.
POPOVER_INSET = (8, 9)


def die(msg, code=2):
    print(msg, file=sys.stderr)
    sys.exit(code)


def app():
    pid = int(os.environ.get("OWLERY_PID", "0"))
    desktop = Atspi.get_desktop(0)
    seen = []
    for i in range(desktop.get_child_count()):
        a = desktop.get_child_at_index(i)
        if a is None:
            continue
        try:
            apid = a.get_process_id()
        except Exception:
            apid = -1
        seen.append(f"{a.get_name()!r}(pid {apid})")
        if (pid and apid == pid) or (not pid and a.get_name() == "owlery"):
            return a
    die(f"no AT-SPI application with pid {pid}; registered: {', '.join(seen) or 'none'}")


def kids(a):
    try:
        n = a.get_child_count()
    except Exception:
        return
    for i in range(n):
        try:
            c = a.get_child_at_index(i)
        except Exception:
            continue
        if c is not None:
            yield c


def showing(a):
    try:
        return a.get_state_set().contains(SHOWING)
    except Exception:
        return False


def walk(a, depth=0):
    """Showing nodes only: a hidden tab or a folded sidebar is not on screen,
    and a button there must not satisfy a check about the screen."""
    if depth > 80:
        return
    for c in kids(a):
        if not showing(c):
            continue
        yield c
        yield from walk(c, depth + 1)


def role(a):
    try:
        return a.get_role_name()
    except Exception:
        return "?"


def name(a):
    try:
        return a.get_name() or ""
    except Exception:
        return ""


def first_label(a):
    """The text of the first label inside `a`. A menu row is a button holding a
    name and a key ("Rename", "F2"), so its accessible name may be both run
    together; the first label is the item's name alone."""
    if role(a) == "label":
        return name(a)
    for c in kids(a):
        t = first_label(c)
        if t:
            return t
    return ""


def extents(a, ct=WINDOW):
    e = Atspi.Component.get_extents(a, ct)
    return e.x, e.y, e.width, e.height


def centre(a, ct=WINDOW):
    x, y, w, h = extents(a, ct)
    return x + w // 2, y + h // 2


def toplevel(title=None):
    """The main window, or the dialog called `title`."""
    tops = [c for c in kids(app()) if showing(c)]
    if title is None:
        # The main window is the one whose title ends in "Owlery".
        for t in tops:
            if name(t).endswith("Owlery"):
                return t
        if tops:
            return tops[0]
    else:
        for t in tops:
            if name(t) == title:
                return t
    die(f"no toplevel {title!r}; showing: {[name(t) for t in tops]}")


def find_row(text):
    """The list row with a label reading exactly `text`, and its list."""
    for node in walk(toplevel()):
        if role(node) != "list":
            continue
        for row in kids(node):
            if role(row) != "list item" or not showing(row):
                continue
            labels = [name(n) for n in walk(row) if role(n) == "label"]
            if text in labels:
                return row, node
    return None, None


def menu_root():
    """The open context menu: the menu-role ancestor of a showing "Go to folder"
    item. That item is offered on every right-click (it is about the folder, not
    the rows), so it is the one thing every open menu contains."""
    roots = []
    for top in kids(app()):
        for node in walk(top):
            if role(node) in BUTTON_ROLES and first_label(node) == "Go to folder":
                roots.append(node)
    for item in roots:
        a = item
        for _ in range(12):
            try:
                parent = a.get_parent()
            except Exception:
                break
            if parent is None:
                break
            if role(parent) in MENU_ROLES:
                return parent, item
            # What GTK 4.24 actually does (seen 2026-10-31): the popover is a
            # plain "panel" child of the list it is parented to, with no menu
            # role anywhere above the item. The child of that list is the menu.
            if role(parent) == "list":
                return a, item
            a = parent
    return None, (roots[0] if roots else None)


def main():
    if len(sys.argv) < 2:
        die(__doc__)
    cmd, args = sys.argv[1], sys.argv[2:]

    if cmd == "root":
        x, y, w, h = extents(toplevel(args[0] if args else None))
        print(x, y, w, h)

    elif cmd == "focus":
        for node in walk(toplevel(args[0])):
            if node.get_state_set().contains(Atspi.StateType.FOCUSED):
                print(name(node) or first_label(node) or "")
                return
        die("no control has keyboard focus")

    elif cmd == "check":
        for node in walk(toplevel(args[1])):
            if role(node) in ("check box", "checkbox") and args[0] in (name(node), first_label(node)):
                print(*centre(node))
                return
        die(f"no showing checkbox labelled {args[0]!r}")

    elif cmd == "buttons":
        label = args[0]
        top = toplevel(args[1] if len(args) > 1 else None)
        found = []
        for node in walk(top):
            if role(node) in BUTTON_ROLES and first_label(node) == label:
                states = node.get_state_set()
                # GTK 4 publishes `sensitive` and never `enabled`, so requiring
                # both read every live button as dead.
                sensitive = states.contains(SENSITIVE)
                cx, cy = centre(node)
                desc = (node.get_description() or "").replace("\n", " ")
                found.append((cx, cy, "yes" if sensitive else "no", desc))
        if not found:
            die(f"no showing button labelled {label!r}")
        for cx, cy, s, d in sorted(found):
            print(cx, cy, s, d)

    elif cmd in ("row", "rows", "below"):
        row, lst = find_row(args[0])
        if row is None:
            die(f"no showing list row with a label {args[0]!r}")
        if cmd == "row":
            cx, cy = centre(row)
            print(cx, cy, "yes" if row.get_state_set().contains(SELECTED) else "no")
        elif cmd == "rows":
            for r in kids(lst):
                if role(r) != "list item" or not showing(r):
                    continue
                labels = [name(n) for n in walk(r) if role(n) == "label" and name(n)]
                sel = "yes" if r.get_state_set().contains(SELECTED) else "no"
                print(f"{labels[0] if labels else '?'}\t{sel}")
        else:
            # Below the last row, inside the list. GtkViewport gives the list the
            # whole viewport, so this is the list's own empty space — the place
            # `row_at_y` answers "nothing" — and not some other widget's.
            lx, ly, lw, lh = extents(lst)
            last = max((extents(r)[1] + extents(r)[3]) for r in kids(lst) if showing(r))
            if ly + lh - last < 30:
                die(f"no empty space below the rows: list ends {ly + lh}, rows end {last}")
            print(lx + lw // 2, min(last + 40, ly + lh - 10))

    elif cmd == "label":
        for node in walk(toplevel()):
            if role(node) == "label" and name(node) == args[0]:
                return
        sys.exit(1)

    elif cmd == "menu":
        root, item = menu_root()
        if root is None:
            if item is not None:
                die(f"a 'Go to folder' item is showing but no ancestor has a menu role; "
                    f"its parents' roles: {ancestry(item)}")
            sys.exit(1)  # no menu open: a legitimate answer, not an error
        items = [n for n in walk(root) if role(n) in BUTTON_ROLES]
        for n in items:
            print(first_label(n))
        # Where to click each item. Two ways to know, and which was used is
        # printed: GTK's window-relative extents for the popover's children, if
        # they land near the click that opened it (they should, the menu is
        # pointed at that click); otherwise the click plus each item's offset
        # inside the popover.
        click = tuple(int(v) for v in args[:2]) if len(args) >= 2 else None
        rx, ry, _, _ = extents(root)
        plausible = click is not None and abs(rx - click[0]) < 60 and abs(ry - click[1]) < 60
        if click is None or plausible:
            print("# coordinates: window extents", file=sys.stderr)
            for n in items:
                cx, cy = centre(n)
                print(f"@ {first_label(n)}\t{cx} {cy}")
        else:
            print(f"# coordinates: click {click} + offset in popover + inset {POPOVER_INSET}"
                  f" (window extents put the popover at {rx},{ry})", file=sys.stderr)
            for n in items:
                ox, oy = offset_within(n, root)
                _, _, w, h = extents(n, PARENT)
                print(f"@ {first_label(n)}\t{click[0] + POPOVER_INSET[0] + ox + w // 2} "
                      f"{click[1] + POPOVER_INSET[1] + oy + h // 2}")

    elif cmd == "menu-gone":
        # Waits, because a popover's close is animated and the tree lags it.
        deadline = time.monotonic() + 3
        while time.monotonic() < deadline:
            if menu_root()[0] is None:
                return
            time.sleep(0.1)
        sys.exit(1)

    else:
        die(__doc__)


def offset_within(node, root):
    """Sum of PARENT-relative offsets from `node` up to `root`."""
    ox = oy = 0
    a = node
    while a is not None and a != root:
        x, y, _, _ = extents(a, PARENT)
        ox, oy = ox + x, oy + y
        a = a.get_parent()
    return ox, oy


def ancestry(a):
    out = []
    for _ in range(12):
        try:
            a = a.get_parent()
        except Exception:
            break
        if a is None:
            break
        out.append(role(a))
    return out


if __name__ == "__main__":
    main()
