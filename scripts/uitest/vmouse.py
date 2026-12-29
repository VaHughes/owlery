# SPDX-License-Identifier: GPL-3.0-or-later

"""A virtual pointer, so drag-and-drop can be tested at all.

logind's uaccess ACL gives the seat user rw on /dev/uinput, so this needs no
root and raises no polkit prompt. Relative motion (not absolute) because an
absolute device gets classified as a tablet and takes a different path through
libinput; the cursor position is read back from the compositor and corrected in
a loop, which also absorbs pointer acceleration.
"""
import fcntl, os, struct, subprocess, sys, time

UINPUT_IOCTL_BASE = 0x55
def _iow(nr, size): return (1 << 30) | (size << 16) | (UINPUT_IOCTL_BASE << 8) | nr
def _io(nr):        return (0 << 30) | (0 << 16)   | (UINPUT_IOCTL_BASE << 8) | nr
UI_SET_EVBIT, UI_SET_KEYBIT, UI_SET_RELBIT = _iow(100,4), _iow(101,4), _iow(102,4)
UI_DEV_CREATE, UI_DEV_DESTROY = _io(1), _io(2)
EV_SYN, EV_KEY, EV_REL = 0, 1, 2
REL_X, REL_Y, REL_WHEEL, SYN_REPORT, BTN_LEFT, BTN_RIGHT = 0, 1, 8, 0, 0x110, 0x111

class VMouse:
    def __enter__(self):
        self.fd = os.open("/dev/uinput", os.O_WRONLY | os.O_NONBLOCK)
        for ev in (EV_KEY, EV_REL, EV_SYN): fcntl.ioctl(self.fd, UI_SET_EVBIT, ev)
        # Right as well as left: the pane's context menu is the one thing here
        # only a secondary button reaches.
        for b in (BTN_LEFT, BTN_RIGHT): fcntl.ioctl(self.fd, UI_SET_KEYBIT, b)
        for a in (REL_X, REL_Y, REL_WHEEL): fcntl.ioctl(self.fd, UI_SET_RELBIT, a)
        dev = struct.pack("80sHHHHi", b"owlery-test-mouse", 0x03, 0x1234, 0x5678, 1, 0)
        dev += b"\0" * (4 * 64 * 4)
        os.write(self.fd, dev)
        fcntl.ioctl(self.fd, UI_DEV_CREATE)
        time.sleep(1.0)   # let the compositor notice the new device
        return self
    def __exit__(self, *a):
        fcntl.ioctl(self.fd, UI_DEV_DESTROY); os.close(self.fd)
    def _ev(self, t, c, v):
        os.write(self.fd, struct.pack("llHHi", 0, 0, t, c, v))
    def _syn(self): self._ev(EV_SYN, SYN_REPORT, 0)
    def rel(self, dx, dy):
        if dx: self._ev(EV_REL, REL_X, dx)
        if dy: self._ev(EV_REL, REL_Y, dy)
        self._syn()
    def button(self, down, which=BTN_LEFT):
        self._ev(EV_KEY, which, 1 if down else 0); self._syn()
    def wheel(self, clicks):
        """Scroll under the pointer: negative is down, one click at a time so
        GTK's kinetic scrolling does not turn a burst into a fling."""
        step = 1 if clicks > 0 else -1
        for _ in range(abs(clicks)):
            self._ev(EV_REL, REL_WHEEL, step); self._syn(); time.sleep(0.03)

def pos():
    x, y = subprocess.run(["hyprctl","cursorpos"], capture_output=True, text=True).stdout.split(",")
    return int(x), int(y)

def warp(x, y):
    """Put the pointer exactly on (x, y), via the compositor.

    Chasing a target with relative deltas cannot be made accurate: libinput
    accelerates a fast large delta into the screen edge and decelerates a slow
    small one to nothing, and neither end is predictable from outside. Hyprland
    will place the pointer exactly, so precision comes from the compositor and
    the virtual device is left doing only what the compositor will not do —
    press buttons, and emit the continuous motion a drag needs.
    """
    subprocess.run(
        ["hyprctl", "repl", f"return hl.dispatch(hl.dsp.cursor.move({{x = {x}, y = {y}}}))"],
        capture_output=True, check=False,
    )
    return pos()

def travel(m, dx_sign, until, settle=0.008):
    """Drag-speed motion toward `until` on x, emitted as real relative events.

    A warp does not necessarily carry a drag with it, and the destination here is
    a whole pane rather than a row, so this needs to be genuine motion but not
    accurate motion.
    """
    for _ in range(300):
        x, _y = pos()
        if (dx_sign > 0 and x >= until) or (dx_sign < 0 and x <= until):
            return True
        m.rel(12 * dx_sign, 0)
        time.sleep(settle)
    return False

if __name__ == "__main__":
    tx, ty = int(sys.argv[1]), int(sys.argv[2])
    print(f"asked {tx},{ty} -> got {warp(tx, ty)}")
