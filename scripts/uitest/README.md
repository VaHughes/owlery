# Tests that need a running window

Everything else in this repository is tested without a display. Some things cannot be: what
a *pointer* does — press, move, release — is not reachable from a keyboard or a unit test,
and neither is where the keyboard focus ends up after a widget that had it is destroyed.
These scripts drive the real application for the wiring around decisions that are already
unit-tested, and mostly assert by reading files back off the server.

Bugs only they could find:

- a single click on a file row **uploaded the file**, because `GtkListBox` activates on
  single click by default;
- **dropping a file on a tab did nothing**, because the hook was cleared by the screen that
  replaced it, while every unit test of the drop logic passed;
- a `RefCell` held across the row-activated callback, which is a panic rather than a wrong
  answer;
- the remote pane's **host name squeezed to "…"** by a long path beside it;
- **Go to folder refused every folder**, because it reused the rename prompt's rule that a
  name may not contain a slash;
- **Settings was taller than the screen at 125% scaling**, with "Done" off the bottom;
- **the queue divider gave the queue height and the list none of it**, and the height was
  never saved, because `GtkPaned` claims the pointer sequence.

## First transfer on a private desktop

```bash
cargo build --workspace --locked
scripts/uitest/first-transfer.sh
```

This test starts its own headless Sway, session bus and loopback SSH server.
It needs OpenSSH (including `sshd`), Sway, wtype, grim, jq, Python 3,
dbus-daemon and busctl. Run as a regular user. It needs no existing
compositor, input device, rig or SSH setup. It generates a temporary home,
encrypted key and host key, cancels the first trust prompt, accepts the next,
retries a wrong passphrase and checks both transfer directions with `cmp`.
An unrelated bus client and a directly invoked helper must receive no secrets.
Closing the window must leave the queue running. Ending the session must stop it.
For the native build the test also restarts the daemon and queues a download
with no window open. On launch the window must pick up the waiting passphrase
question once and the downloaded file must match.

To test an extracted package, set `OWLERY_TEST_BIN_DIR` to its `usr/bin` directory.
Use `--flatpak` to test an installed user bundle. Set `FLATPAK_USER_DIR` for a
separate user installation and `FLATPAK_PORTAL` if the portal binary is outside
`/usr/lib`. Set `OWLERY_UITEST_WORK` to a new directory to retain captures in
`shots/`. The pictures contain local paths and login names. Keep them private.

## Running the tests that use the rig

```bash
./spike/rig/setup.sh            # the SFTP server they transfer to
cargo build                     # clippy does not produce a binary; build first
./scripts/uitest/drag.sh        # drag files both directions, with a real pointer
./scripts/uitest/click.sh       # one click selects; it does not connect
./scripts/uitest/keys.sh        # Enter twice in a pane does not drop the session
./scripts/uitest/bookmarks.sh   # save, follow, reopen and forget a bookmark
./scripts/uitest/conflict.sh    # replace one file of a batch, keep the rest, keep both
./scripts/uitest/settings.sh    # applies, saves, repaints, and scrolls keyboard focus into view
./scripts/uitest/delete.sh      # Delete asks first, and the reflex Enter says no
./scripts/uitest/queue.sh       # speed, time left, and what a finished run says
./scripts/uitest/navigate.sh    # crumbs fold, and the header still fits on one line
./scripts/uitest/tabs.sh        # a second tab is a second session; relaunch brings both back
./scripts/uitest/tabdrop.sh     # a file dragged onto a tab's button lands in that tab's folder
./scripts/uitest/tabreorder.sh  # a tab dragged along the strip lands where it was dropped
./scripts/uitest/edit.sh        # edit, save, recover a server conflict, stop
./scripts/uitest/sync.sh        # the sync plan appears, cancels cleanly, and runs
./scripts/uitest/automation.sh  # create a watch, close/reopen, pause, resume and remove
./scripts/uitest/remote-copy.sh # review/copy across saved sites, compare versions
./scripts/uitest/bandwidth.sh   # invalid-time refusal, saved schedule and reopening
./scripts/uitest/bridge.sh      # share a session, approve a command, read the audit
./scripts/uitest/divider.sh     # drag the queue divider: the list grows, the height is kept
./scripts/uitest/up.sh          # click Up on both panes: one folder up, dead at /
./scripts/uitest/menu.sh        # right-click: items, selection, New folder, Delete
./scripts/uitest/geometry.sh    # resized, maximized, relaunched, clamped: what is kept
./scripts/uitest/geometry-honest.sh mutter  # the same on GNOME's compositor, headless
./scripts/uitest/geometry-honest.sh kwin    # and on KDE's
```

`geometry-honest.sh` needs no rig, no Hyprland and no free desktop. For the S3 and WebDAV
window checks, use the fixture environment described in `protocol-notes.md`:

```bash
python crates/owlery-transport/tests/http_fixture.py python scripts/uitest/http_ui.py
```

`drag.sh` and `queue.sh` print results or screenshots for a person to read. The others exit
non-zero on failure. Screenshots go to `$OWLERY_UITEST_WORK/shots`, default
`/tmp/owlery-uitest`.

## What they need, and why they are not in the gate

- **Hyprland**, for `hyprctl` — exact pointer placement and window geometry.
- **Write access to `/dev/uinput`**, which logind's `uaccess` ACL gives the logged-in seat
  user. No root, and no polkit prompt.
- **`wtype`** and **`grim`**.
- A **free desktop**: another window taking focus mid-run invalidates the result, so the
  scripts check that the active window is Owlery and abort if not.
- **The bus name free**: stop an installed service with `systemctl --user stop owlery-daemon`.

`preflight.sh` refuses to start without the rig, without the tools, or against a build older
than the sources. These do not run in the gate, so if one has not been run lately, do not
assume it passes. Run them one at a time.

## Writing one

- **Placement comes from the compositor, motion from the virtual device.** libinput
  accelerates and decelerates relative motion, so `hl.dsp.cursor.move` places the pointer
  and the uinput device only presses buttons and makes the motion a drag needs.
- **Screenshot pixels are not compositor units.** Divide by the monitor's scale, or a click
  lands below the last row and looks like a broken feature.
- **Find controls over AT-SPI** (`atspi_probe.py`) rather than by coordinates. If you must
  use a coordinate, measure a dialog's footer from its *bottom*. Dialogs grow. In GTK 4 a
  button's role is `button`, it publishes `sensitive` and never `enabled`, and a popover is
  a plain `panel`.
- **The keyboard lands in the remote pane on connect**, and closing a dialog does not
  give it back to the pane that opened it. Click into the pane.
- **Override `XDG_CONFIG_HOME`, not just `HOME`**, or the app writes to your real config.
- **Wait for a window, do not count poll iterations.** `await_title` waits for it to exist.
- **Call `uitest_float_owlery`** after each launch and each dialog, so your own window rules
  do not change the geometry.
- **Remove and remake the uploads folder.** `rm -rf "$UP"/*` does not match dotfiles.
- **Assert on something that only a pass produces.** A check for a sentence that never
  reaches the log passes when nothing happened. Revert the fix once and watch it fail.
- For backwards traversal send `wtype -M shift -k ISO_Left_Tab -m shift`. The keysym alone
  does not give GTK a Shift modifier.
