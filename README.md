# Owlery

Owlery is a native Linux file transfer client. Browse a server beside your local
files, queue a copy with **F5** and close the window while the transfer runs.
Owlery uses OpenSSH for SFTP, including your SSH aliases, keys, agent and jump
hosts. It also speaks FTP, explicit FTPS, S3 and WebDAV.

**0.1.0 is the first public beta.** Try it with disposable copies. See the
[installation and testing guide](BETA.md) for the Arch package, Flatpak
bundle, known limits and how to report a problem. A directory containing
`PREVIEW.txt` is an unsigned local build.

![Owlery showing local files, a remote SFTP folder and the transfer queue](site/screenshots/transfer.png)

## Your first transfer

1. Open Owlery and leave **Two panes** selected. Enter an SSH alias from
   `~/.ssh/config` or an address such as `alex@studio.example.org`. Keep passwords
   out of addresses.
2. Compare the fingerprint with one supplied independently by the server
   administrator. If it matches, choose **Trust this key and connect**. Owlery
   adds the key to your `known_hosts`. For a server you already trust, choose
   **Connect**. Cancel if a key changes unexpectedly.
3. Choose a test folder on the server. Select a small local file on the left
   and press **F5**. Check the queue and the new file on the right. Select a
   different file on the right and press **F5** to download it.
4. For a name conflict, **Skip** leaves the destination alone. **Keep both**
   chooses another name. **Replace** overwrites the destination. A remembered
   choice applies to later copies in that direction. Open History with
   **Ctrl+H** to see which previous versions are still available.

A transfer service owns the queue and asks the window for credentials. It can
keep working when the window closes. Saving a password between sessions is
optional. There are no Owlery accounts, ads or telemetry. Owlery is
[free software under GPL-3.0-or-later](LICENSE).

## Build and run from source

Use Linux, GTK 4.12 or later with development files, OpenSSH, OpenSSL, a
session bus and Rust 1.92 or later. On Arch the system packages include
`base-devel gtk4 openssh openssl`. On Ubuntu 24.04 use `build-essential pkg-config
libgtk-4-dev libssl-dev openssh-client` and a current Rust toolchain.

Build the whole workspace so the password helper sits beside the daemon and
window. Use the same build for all three. Stop any other Owlery instance first,
after checking its queue.

```bash
cargo build --locked --workspace
./target/debug/owlery-daemon
```

In another terminal in the same graphical session, run one of these commands
from the same directory.

```bash
./target/debug/owlery
./target/debug/owlery studio          # Open the SSH alias named studio
./target/debug/owlery --send file.txt # Choose a server for a local file
```

Installed packages start their own daemon.

<!-- source-only -->
See the [developer guide](docs/DEVELOPMENT.md)
for the test rig, on-screen tests and build instructions, and
[CONTRIBUTING.md](CONTRIBUTING.md) for the project's conventions.
<!-- /source-only -->

## Command line and agent access

`owlery-cli` uses the same saved profiles as the window. It lists files, copies or
moves individual files in either direction, deletes a reviewed server file,
previews additive/mirror folder sync, and copies between saved sites. Mutations
require confirmation. Replacement also needs `--replace`. The daemon owns the
queue, snapshots and operation history. See [CLI usage](crates/owlery-cli/README.md)
for syntax and the bounded path/content checks.

**Agent access and approvals** (Ctrl+Shift+A) starts a local MCP endpoint only
when enabled. Share an individual saved SFTP session, then approve each command
in the window, including reads. A separate checkbox permits replacement. Tokens
and grants expire when disabled or when the daemon restarts. Approved transfers
continue in the queue, and the agent audit records their eventual outcome. The
server validates bearer tokens and browser origins and refuses paths outside the
shared roots. It is a local desktop integration, not a sandbox for other programs
running as your user.

## Working with files

The arrow keys move the selection. Enter opens a folder or transfers a file.
A single click selects a row. **F5** copies, and **F6** moves. On a move the
daemon reads the server copy again and compares it with the local file
before removing the original. This costs another read over the network.
Owlery compares the bytes as they arrive without saving an extra copy.
If verification or removal fails, both copies can remain. Check the queue
before repeating a move.

When a transfer resumes after a pause or restart, Owlery can read the
server file again before putting the result in place. A quick reconnect
for a new download can reuse the saved bytes with a lighter check.
See [what to expect on a shared server](BETA.md#limits-to-know).

**Delete** shows a confirmation. **F2** renames a file and **Ctrl+Shift+N**
creates a folder. History can restore retained copies within the limits you set
in Settings. Keep independent backups.

<details>
<summary>Layout, keyboard shortcuts, drag and drop, and bookmarks</summary>

**The divider between the files and the transfers is draggable**, and where you leave it is
where it stays. The window also tiles: it fits half a 1920-wide screen, and stays usable at
a quarter of one. **It reopens at the size you left it**, maximized if it was, shrunk to fit
if the screen is now smaller. Not its position, which on Linux is the window manager's to
choose. On Hyprland, which reports every window as maximized and tiled, Owlery records
nothing and leaves the size to your window rules.

**An owl carries each transfer across its row**, and beats its wings at the rate the
transfer is actually moving — so a stalled one glides and you can tell from across the room
without reading the number. Downloads fly the other way. A paused job's owl is still, and a
transfer whose size the server never sent gets no owl and no bar at all: Owlery does not
draw progress it cannot measure. Turn it off in Settings for the plain bar.

It follows your desktop's light/dark preference — read from the appearance portal, which is
the only signal that distinguishes "wants light" from "hasn't said", so a desktop with no
opinion gets the dark design rather than the light one by accident — and repaints live when
it changes, keeping its own hues either way — unless you pick a side yourself in **Settings** (**Ctrl+,**, or
the button on the connect sheet), which also holds whether passwords may reach the keyring
at all and how large a file Owlery will copy aside before replacing it. Those two were
defaults with no visible control, and a promise nobody can see or change is one you have to
take on trust.

Click **↑ Up** beside either pane's path to go to its parent folder. It is disabled
at the filesystem root. Double-clicking the `..` row or clicking an earlier folder
in the breadcrumb path also goes up.

Keyboard: arrows move, Enter opens a folder or transfers a file, **F5 copies the
selection** — one file, fifty files, or a whole directory tree — **F6 moves it**
instead, **Delete** removes it,
**F2** renames it, **Ctrl+Shift+N** makes a folder, **Tab cycles** bookmarks →
local pane → remote pane → queue, skipping any stop that is empty, and **just typing
jumps** to the file you are spelling — the first name starting with those letters is
selected and scrolled to, and nothing is hidden, so a wrong letter is a wrong highlight
rather than an empty pane (Escape clears what you typed,
Backspace shortens it, or goes up a level when there is nothing to shorten; a second's
pause starts a new word). **Ctrl-O**
goes back to the connect sheet to change host, and **Ctrl-H** switches the panel between the
queue and the history (Enter there undoes the selected operation). **Ctrl-T** opens a new
tab — a whole second window, both panes, its own session — **Ctrl-W** closes one, and
**Ctrl-Tab** moves along the strip. In the queue, Enter pauses, resumes or
retries a job when available. Delete removes a job that can still be cancelled.
A **single click only ever selects** — Enter
or a double click is what acts, in every list, because every action here is one you have to
mean.

**Right-clicking a row opens a menu** — copy, move, rename, measure, edit, delete, new
folder, go to folder, and **Properties** — with each item showing the key that does the
same thing, read from your own keymap so a rebound shortcut is right there. Nothing on it
is a separate code path: every item runs the action its key runs, so a deletion from the
menu asks the same question and keeps the same copy aside. Properties reads the listing
already on screen and asks the server nothing.

**Bookmarks start collapsed** to a single arrow. Click it or press **Ctrl+B** to open
the sidebar; Owlery remembers your choice. Tab skips the sidebar while it is collapsed.

**Drag-and-drop** works between the panes, and from another application onto the remote
pane — a multi-select spanning several directories arrives as one copy per directory,
because a transfer is named relative to a source directory. Dropping onto the local pane is
refused: copying a local file to a local directory is the file manager's job, not ours.

**Bookmarks** live in a sidebar down the left. **Ctrl+D** saves where you are — both panes,
because a place is the remote folder *and* the local one you work on it from — Enter opens a
saved row, Delete forgets it, and typing filters the list by name or by host. Navigating
updates the row you came in on, so a bookmark is a place you return to rather than a place
you once were. Opening one on another host reconnects through the host-key check and the
credential prompt rather than around them. The list is your own file at
`~/.config/owlery/bookmarks.json`; if it will not parse, Owlery says so and refuses to write
over it. Bookmarks support folders and environment labels.

Dropping files on the app icon opens or raises Owlery and holds them until you connect
and explicitly press Send.

</details>

<details>
<summary>Protocols, queue, sync and recovery</summary>

- **Connect** — a sheet listing the `Host` entries in your ssh config, or an address you
  type. Owlery reads that file only for the *names*; what each one means comes from
  `ssh -G`.
- **Trust** — Owlery checks the host key before offering a password or signing in. It compares the key with
  OpenSSH's `known_hosts` (including hashed entries) and shows one of five
  verdicts. A revoked key has no accept button at all; a changed one is gated on retyping
  six characters of the new fingerprint.
- **Credentials** — password- and passphrase-protected hosts work, through an
  `SSH_ASKPASS` helper that asks the daemon, which asks you. Answers are remembered for the
  session, and reach your system keyring only if you tick the box.
- **Browse and transfer** — dual pane, local and remote. F5 sends the selection to the
  other pane: one file, a multi-selection, or a whole directory tree, in either direction.
  Dragging does the same, including from another application onto the remote pane.
- **Getting around** — each pane has a labeled **↑ Up** button beside its path; it goes
  up one folder and is disabled at the filesystem root. The path is a row of clickable
  crumbs, folding in the middle when it is deep so the segments that say where you are
  always survive. Ctrl+G goes to a folder you type; each pane remembers where it has
  been. **Synchronised browsing** moves both panes together by *relative* movement —
  never by copying a path across, since the two sides are
  rooted differently — and says so when it cannot follow rather than silently stopping.
  **Comparison** marks what differs between the panes and stays quiet about what matches,
  including an explicit "can't tell" for the rows where a server sent no date.
- **Tabs** — each one a whole window: its own session, both panes, its own synchronised
  browsing and comparison. The strip only appears once there are two, tabs on the same host
  are told apart by folder, and a bookmark on another host opens beside the session you are
  in rather than over it. Ctrl+T, Ctrl+W, Ctrl+Tab, and drag a tab along the strip to put
  it where you want it. Quit with tabs open and the next launch offers them back — or
  reopens them unasked, if you say so in Settings.
- **A hint bar** along the bottom, naming the keys for wherever the keyboard is — the
  panes, the bookmarks or the queue — because `Delete` means something different in each.
  The keys shown are the keys you have, not the ones Owlery ships with, so moving a
  shortcut moves the hint. Turn it off in Settings once you know them.
- **Bookmarks** — a sidebar of saved places, collapsed by default; the disclosure arrow
  or Ctrl+B opens it and remembers your choice. A place is both panes. Ctrl+D saves,
  Enter opens, and navigating updates the row you came in on. Drag them into **folders**,
  and tag the ones that matter PROD, STAGE or DEV — a label whose colour can never be the
  alarm red, because that is reserved for the things that really are alarming.
- **Settings** — theme (including adopting the desktop's own colours, live, while the alarm
  colours stay ours), one pane or two, tighter rows, a speed limit, whether passwords may
  reach the keyring at all, and the ceiling on what is copied aside before an overwrite.
  Every control applies and saves on touch; the daemon reads them when they matter, so a
  change takes effect without restarting it.
- **Custom shortcuts** — close the window and edit the `shortcuts` object in
  [the settings file](BETA.md#choose-a-build). For example,
  `"shortcuts": {"cancel-job": "ctrl+u"}` changes the key for removing a
  queue entry. Use an empty string to unbind an action. Reopen the window
  and check the hints. Owlery logs conflicts and protects the keys needed
  for navigation and typing filenames.

- **Conflicts** — compare sizes and dates, then skip, replace or keep both.
  When retention is on and the file fits the limit, a copy of the previous
  version can be restored from History. Restoring to a server queues a new
  transfer.
- **The queue** belongs to the daemon. You can close the window during a
  transfer and reopen it to check progress. A temporary failure shows
  "trying again" during backoff. **Pause** keeps the resume point. **Cancel**
  gives it up. Once the final request has started, wait for its result.
  **Review required** means the operation may already have happened.
  Check both folders before starting again. See the [recovery steps](BETA.md#try-a-round-trip).
- **Import from FileZilla and PuTTY** — your saved sites become ordinary `Host` entries in
  your ssh config, so Owlery knows them and so do `ssh` and `scp`. It shows exactly what it
  will add before adding anything, appends and never rewrites, leaves any name already in
  your config alone, and **does not carry saved passwords across** — it counts them and says
  so, and Owlery asks you instead. FileZilla's FTP sites become bookmarks, keeping
  the folders you filed them in. Open them directly from **Saved sites** on the
  Connect screen. The one thing an import changes is
  FileZilla's plain `FTP`, which encrypts only when a server offers to: it arrives as
  `ftps://`, which requires it, and says so — a connection that fails is better than one
  that quietly sends your password in the clear.
- **Your ssh-agent, used** — because `ssh(1)` is what connects, an agent-held key works
  with no configuration. If you run the daemon as a systemd unit and your agent is not in
  the manager's environment, Owlery finds the socket in the conventional places rather than
  leaving you with an unexplained "Permission denied"; it says which agent it found either
  way. `ForwardAgent yes` in your ssh_config works for the same reason everything else in
  it does.
- **FTP and FTPS, for the servers that still only speak them.** Typed on the connect sheet
  as `ftps://user@host` or `ftp://user@host`, and stored that way wherever a host is stored,
  so a bookmark or a restored tab names an FTP server with the same string an SFTP one uses
  an alias. FTPS is checked against the system's trust store, like a browser; plain FTP
  gets the alarm card with Cancel as the default and a red line across the session for as
  long as it is open. SFTP stays the headline. Plain FTP cannot be chosen by accident — the type that
  represents it cannot be written down without a warning — and connecting without encryption
  asks first, with the same rules as the host-key alarm, because the password is about to
  cross the wire in the clear.
- **Edit a file on the server in place** — Ctrl+E fetches it, opens it in your editor, and
  sends it back every time you save. The daemon watches for changes even while
  the window is closed. History can restore retained versions within your limits.
  If Owlery detects a change on the server while you had the file open, the save is
  **refused** rather than allowed to overwrite them, and your version stays where it is —
  the message says which of those happened. A bar names what is open and how many times it
  has gone back; Ctrl+Shift+E stops. After a refused or failed save, **Open server version**
  (Ctrl+Alt+E) opens a fresh working copy and keeps the previous one, whose path is shown
  in the bar. Saving in the old editor no longer sends anything; saving in the new one
  uses the newly fetched version as its baseline. Idle sessions are checked about every
  15 seconds, with a 16 MiB read limit and a 10-second timeout. A check that cannot finish
  says so; guarded saving remains available. A server change offers recovery without
  writing over the file an external editor may still have open. By default it opens with
  whatever your desktop uses for that file type; name an editor in Settings if you prefer.
- **Sync a folder to the other pane's** — Ctrl+Shift+S looks at both, then shows you a list
  of exactly what it would do, with the reason beside every row. Nothing has happened at
  that point: cancel and the two folders are as they were. It adds and replaces by default;
  a tick makes it a mirror that also deletes. Three kinds of row arrive unticked because
  they are the ones that can cost you something — a copy over there that is newer than
  yours, a pair that might already match, and a mirror's deletions when they look like an
  accident rather than an intention. Files you leave out are also protected from being
  deleted over there.
- **Scheduled and watched sync** — Automations / Ctrl+Shift+J saves additive SFTP jobs
  with a name, two absolute folder paths, exclusions and an optional replacement policy.
  Scheduled jobs upload or download at intervals of at least one minute, measured from
  the previous run's completion. Watched jobs upload local changes after at least two
  seconds of quiet. They survive daemon restarts and can be paused, resumed, run now or
  removed. Replacements start disabled; newer or uncertain destination copies are held
  for an interactive decision, and established upload baselines prevent a later run from
  silently adopting somebody else's server edits. The daemon checks the destination
  again immediately before committing a guarded transfer. Jobs never mirror deletions.
  Current bounds: 64 saved jobs, 20,000 entries per tree, and 64 MiB for destination
  content verification. FTP/FTPS automation and remote-folder watching are not offered.
- **Mid-file reconnect, proven** — `owlery-testkit` cuts a live connection mid-transfer and
  the daemon recovers on its own retry. The evidence is the proxy's own byte count, not our
  bookkeeping.

</details>

For server-specific behaviour see [protocol notes](protocol-notes.md).
Native SMB is deferred. The local pane can use an already-mounted share.
Hardware FIDO2 authentication still needs validation.

## Reporting issues

See [the beta guide](BETA.md#report-a-problem) for useful details to include.
Report security issues [privately](SECURITY.md).

<!-- source-only -->
## The files

| Path | What it holds |
|---|---|
| [`crates/`](crates/) | The code. `owlery-transport` (SFTP, FTP/FTPS, S3/WebDAV, `known_hosts`, host-key verdicts), `owlery-daemon` (the queue, transfer engine, journal, snapshots and D-Bus), `owlery-gtk` (the window), `owlery-theme`, `owlery-settings`, `owlery-cli`, and `owlery-testkit` (test servers and a proxy that cuts live connections). |
| [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) | The crate layout, the D-Bus surface, the decisions already made and the seventeen invariants a change must not break. |
| [`docs/DEVELOPMENT.md`](docs/DEVELOPMENT.md) | Build, run, test and package, plus every gotcha that has cost real time. |
| [`CONTRIBUTING.md`](CONTRIBUTING.md) | What Owlery promises, and how to get set up. |
| [`protocol-notes.md`](protocol-notes.md) | How S3 and WebDAV behave, and their limits. |
| [`packaging/`](packaging/) | The Arch package and the Flatpak. |
| [`scripts/`](scripts/) | The gate, the release script and the [on-screen tests](scripts/uitest/README.md). |
| [`spike/rig/`](spike/rig/) | The local SFTP, FTP and FTPS servers the tests use. |
| [`site/`](site/) | The owlery.io pages. |

<!-- /source-only -->

## Licence

Owlery is free software: you can redistribute it and/or modify it under the terms of the
**GNU General Public License as published by the Free Software Foundation, either version 3
of the License, or (at your option) any later version** — `GPL-3.0-or-later`.

It is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without
even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
[GNU General Public License](LICENSE) for more details.
