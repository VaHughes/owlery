# Development

How to build, run, test and deploy Owlery, the conventions the code follows, and the
gotchas that have cost real time. The structure and invariants are in `ARCHITECTURE.md`.

## Setup

System packages (Arch names; adjust for your distro): `gtk4 openssh openssl`. A Rust
toolchain of **1.92 or newer** (the workspace `rust-version`). Python 3 runs the
publication checks in the gate, the local server fixtures and the desktop
tests. Building and running the application itself requires no Python.

No libsecret: the OS keyring is reached over the Secret Service D-Bus API, so there is
nothing to link against. At runtime a Secret Service *provider* (gnome-keyring, KWallet)
is needed only to remember a password. `CONTRIBUTING.md` says the same for contributors,
plus the promises a change must not break.

## Everyday commands

```bash
./scripts/gate.sh          # fmt, clippy -D warnings, tests, palette check — run before committing
./spike/rig/setup.sh       # local SFTP server on :2222, and FTP on :2121 / FTPS on :2122.
                           # Binds those ports unconditionally — see the gotcha below before
                           # running it from a second checkout or a worktree.
cargo run -p owlery-daemon # the daemon; OWLERY_SSH_CONFIG points ssh at a specific config
cargo run -p owlery-gtk                    # the connect sheet
cargo run -p owlery-gtk -- <alias> [path]  # skip it; path defaults to the server's
cargo run -p owlery-gtk -- --send <file>...   # files to upload, as a drop on the icon does
OWLERY_SSH_CONFIG=$PWD/spike/rig/ssh_config cargo run -p owlery-gtk -- spike-direct
cargo run -p owlery-gtk -- ftp://owlery@127.0.0.1:2121   # the FTP rig; password owlery
```

`./scripts/gate.sh` runs the publication regression tests, `cargo fmt --all -- --check`,
`cargo clippy --locked --workspace --all-targets -- -D warnings`,
`cargo test --locked --workspace` and `scripts/check-no-literal-hex.sh`.
CI runs the workspace tests in a private D-Bus session on Ubuntu 24.04 and has
separate MSRV and advisory jobs. The gate does not run the publication
scan, `scripts/check-publication.py`.

For a source build, run the matching daemon too. Check for a packaged service
on the same bus before starting it. `<alias>` is a `Host` entry from `~/.ssh/config`; Owlery reads that file only
to list the names and `ssh -G` answers what each means. One instance: a second `owlery`
while the window is open hands its arguments to the running window, so `owlery <host>`
from a second terminal opens a tab and a drop on the icon works whether or not it is up.

### The rig, and the two kinds of green

Rig-dependent tests skip themselves (passing, with a reason) when it is down, so a clean
clone is green. **Do not "fix" a rig test by weakening what it checks.**

**A green gate with the rig down means about thirty tests did not run**, including every
transfer, delete, rename and undo end to end. `gate.sh` says which of the two kinds of
green it is. Start the rig before
believing anything about the transport or the daemon.

`spike/rig/setup.sh` regenerates a local sshd on
127.0.0.1:2222 (throwaway keys, touches nothing in your real `~/.ssh`) and brings up
pyftpdlib on 2121 (plain) and 2122 (FTPS, self-signed) in a venv under `spike/rig/`.
`owlery-testkit` builds on it with a proxy (`chaos.rs`) that can cut a live connection
mid-transfer and throttle it, which is how the mid-file resume claim is tested rather than
asserted.

### UI tests (not in the gate)

Start with `cargo build --workspace --locked` and
`scripts/uitest/first-transfer.sh`. This script starts a private headless Sway,
bus and SSH server. It exercises the short connect sheet, declining then
trusting a key, an incorrect passphrase, retry, both transfer directions
and the lifetime of pending questions. Point `OWLERY_TEST_BIN_DIR` at the
package's `usr/bin` or pass `--flatpak` for an installed bundle. Keep those
binaries unchanged during the run. See [the prerequisites](../scripts/uitest/README.md#first-transfer-on-a-private-desktop).

The Hyprland scripts in `scripts/uitest/` drive the real window with a virtual
pointer built on `/dev/uinput` for drag-and-drop, synthetic keys (`wtype`),
screenshots with `grim` and geometry from `hyprctl`. They need write access
to `/dev/uinput` and a desktop nobody is touching. Run them by hand outside CI.

```bash
./spike/rig/setup.sh            # the servers they transfer to
cargo build                     # clippy does not produce a binary; build first
./scripts/uitest/drag.sh        # drag-and-drop, with a virtual pointer
./scripts/uitest/click.sh       # single click selects, never acts
./scripts/uitest/keys.sh        # Enter twice in a pane does not drop the session
./scripts/uitest/bookmarks.sh   # save, follow, reopen and forget a bookmark
./scripts/uitest/conflict.sh    # replace one file of a batch, keep the rest, keep both
./scripts/uitest/settings.sh    # the screen applies, saves, and the daemon reads it
./scripts/uitest/delete.sh      # the confirmation defaults to not deleting
./scripts/uitest/queue.sh       # speed, time left, and what a finished run says
./scripts/uitest/navigate.sh    # crumbs fold, and the header still fits on one line
./scripts/uitest/tabs.sh        # a second tab is a second session; quit and relaunch brings both back
./scripts/uitest/tabdrop.sh     # a file dragged onto another tab's button lands in that tab's folder
./scripts/uitest/tabreorder.sh  # a tab dragged along the strip lands where it was dropped
./scripts/uitest/edit.sh        # Ctrl+E opens a file, saving sends it back
./scripts/uitest/sync.sh        # the sync plan appears, cancels cleanly, and runs
./scripts/uitest/divider.sh     # drag the queue divider; the list grows with it and the height keeps
./scripts/uitest/up.sh          # click Up on both panes; dead at /, keyboard stays in the pane
./scripts/uitest/menu.sh        # right-click menu: items, selection rules, New folder, Delete
./scripts/uitest/geometry.sh    # the window comes back the size it was left; a tile or the card is never kept
```

The Hyprland scripts use `preflight.sh` and refuse to start without the rig, without the
tools, or against a build older than the sources. Screenshots go to
`$OWLERY_UITEST_WORK/shots` (default `/tmp/owlery-uitest`). `scripts/uitest/README.md`
lists the bugs these have found that no headless test could, and the things about driving a
compositor that cost real time. No uitest drives the FTP path yet. If a
script has not been run lately, do not assume it passes.

Since 2026-10-04, bookmarks default to collapsed; a script that uses sidebar rows
must explicitly open it or seed `bookmarks_collapsed: false` in its isolated settings.
The scripts export `OWLERY_UITEST=1`, so a window rule of your own can leave test windows
alone. Isolating HOME and the config does not isolate compositor rules, so keep calling
`uitest_float_owlery` (`preflight.sh`) after each launch and each dialog: it floats the
test's own windows back to the shape the scripts were written against.

**A locked or blanked desktop looks like a focus bug.** Behind a session lock a new window
never takes focus, a `focus` dispatch returns `ok` and changes nothing, and `grim` waits
forever for a frame. Check `dpmsStatus` in `hyprctl monitors -j` and take one screenshot
before debugging focus. Never type to get past the lock: the focus guard is the only thing
between `wtype` and its password field.

**Some Hyprland setups suppress every client's maximize request** (`suppress_event =
"maximize"` on `.*`, which Omarchy ships). There `gtk_window_maximize` does nothing, and
only a compositor rule or keybinding maximizes.

### Running the daemon the way it ships

`crates/owlery-daemon/data/owlery-daemon.service` is a systemd **user** unit. Install
`owlery-daemon` and `owlery-askpass` side by side in `~/.local/bin` (the daemon finds the
helper next to its own executable), copy the unit to `~/.config/systemd/user/`, and
`systemctl --user enable --now owlery-daemon`. Run `systemd-analyze --user verify` on any
unit change. Test the daemon this way, not from `target/debug`, before believing anything
about packaging: five bugs were only reachable as properties of the unit (see gotchas), and
the fifth stopped it connecting to anything at all while every test stayed green.

**Run the window from the same folder as the daemon.** The daemon answers password prompts
and Agent Bridge approvals only to an `owlery` installed beside it (`docs/ARCHITECTURE.md`,
"Who may call what on the bus"). A window from `target/debug` talking to a daemon in
`~/.local/bin` is refused, with a message naming the folder. Either install both, or run
both from `target/debug`.

Install `crates/owlery-gtk/data/io.owlery.Owlery.desktop` into
`~/.local/share/applications/` and dropping files on Owlery's icon in a dock or launcher
runs `owlery --send %F`. The icon it names lives beside it and has to be installed too, or
every launcher draws a placeholder:

```bash
install -Dm644 crates/owlery-gtk/data/icons/hicolor/scalable/apps/io.owlery.Owlery.svg \
  ~/.local/share/icons/hicolor/scalable/apps/io.owlery.Owlery.svg
gtk-update-icon-cache -f -t ~/.local/share/icons/hicolor
```

A copy of the `.desktop` file in `~/Desktop` also needs `chmod +x` and
`gio set <file> metadata::trusted true`, or the desktop shows it as an untrusted launcher.

### The Arch package

`packaging/arch/PKGBUILD` is the package, written to be the AUR's `owlery` unchanged. To
build from a checkout instead of a release tarball:

```bash
packaging/arch/build-local.sh                    # build from HEAD into a temp dir

# Separate clean-container test
DIR=$(mktemp -d)
REPORT_DIR=$(mktemp -d)
packaging/arch/build-local.sh --source-only "$DIR"
sudo "$PWD/packaging/arch/fresh-install/run.sh" "$DIR" "$REPORT_DIR"
```

`build-local.sh` archives the current commit and refuses a dirty tree. Use a
fresh directory for `DIR` and set `REPORT_DIR` outside it. The clean-container
proof in `run.sh` uses systemd-nspawn and needs root. It downloads and
signature-checks an Arch bootstrap image, builds the package in one container with only
`base-devel` and the PKGBUILD's dependencies, installs it in a second that has never seen
Owlery, boots that one with a private network, and drives the installed daemon: activation,
upload, download, a download to `/tmp`, credential handling, a SIGKILL
mid-transfer in each direction, the window starting on a headless compositor, and
`pacman -R`. About six minutes and 1.5 GB of downloads. The containers live under
`/var/lib/machines/owlery-fresh*` and are removed at the end unless `--keep` is passed.

What the package does that the tree's own files do not:

- **The unit's `ExecStart` is rewritten to `/usr/bin`.** The unit in the tree runs
  `~/.local/bin`, for the local install above; `package()` rewrites it and checks the result.
- **The daemon is D-Bus activated** (`crates/owlery-daemon/data/io.owlery.Daemon.service`).
  The first call to `io.owlery.Daemon` starts `owlery-daemon.service` through systemd, so
  the sandbox still applies. Nobody has to run `systemctl` to transfer a file. Automations
  with no window open still need `systemctl --user enable owlery-daemon`, which the
  install message says.
- **Build paths are remapped.** See the gotcha "A Rust binary records where it was built".

Once the package is installed on a development machine, activation applies there too: a
uitest whose window calls the bus before the script's own `target/debug` daemon has taken
the name will start the installed daemon instead. `scripts/test-cli.sh` starts a private
bus with service activation disabled and checks the daemon PID before issuing commands. On
2026-12-08 a full uitest run lost sixteen scripts to this: a late bus call as `settings.sh`
ended activated the packaged daemon, and every later preflight refused, correctly. When
running the scripts back to back, `systemctl --user stop owlery-daemon` before each one.
Preflight asks `NameHasOwner` rather than reading `busctl --user list`, which lists an
activatable name even when nothing is running.

The two installs do not mix. A unit in `~/.config/systemd/user` and binaries in
`~/.local/bin` shadow the packaged ones, so remove them before `pacman -U`. To try a daemon change against an installed
package, commit it and run `packaging/arch/build-local.sh`. Finish active
jobs and close the window. Install the new package
with `sudo pacman -U`. Reload the user units with
`systemctl --user daemon-reload` and run `systemctl --user restart owlery-daemon`.
Check the service's `MainPID` and compare its `/proc/PID/exe` with the
packaged executable. An unchanged package version cannot identify a rebuild.

### Releases

`scripts/release.sh VERSION [--out DIR] [--sign KEY | --preview] [--arch] [--flatpak]`
builds in temporary storage and writes the results to an empty directory
outside the repository. The default input is a clean commit.

- `owlery-VERSION.tar.gz`: `git archive HEAD`. The PKGBUILD's `source` is this file.
- `owlery-VERSION-vendored.tar.gz`: the same plus `vendor/` and `.cargo/config.toml` from
  `cargo vendor`, so it builds with no network. The Flatpak and distro builders use it.
- With `--arch`, the Arch package built from that vendored tarball with a
  pinned checksum. A local `OWLERY_ARCH_IMAGE` runs makepkg in Podman with
  networking off. A host build records the machine's package list in
  `.BUILDINFO`. Review it before sharing.
- With `--flatpak`, the standalone `io.owlery.Owlery.flatpak` bundle.
- `SHA256SUMS` covers the archives, selected packages and, when signing,
  `owlery-release.asc`. Signing also writes `SHA256SUMS.asc`.

For a local rehearsal use `scripts/release.sh 0.1.0 --preview --arch --flatpak`.
The preview captures all non-ignored changes through a temporary index and
records the tree and base commit in `PREVIEW.txt`. It refuses signing. Use a
fresh extraction directory each time. Previews based on one commit share
timestamps, which can leave a Cargo build using older sources.

Both modes refuse a version that disagrees with `Cargo.toml`, `Cargo.lock`, the
PKGBUILD or the metainfo `<releases>`. The script checks unpacked sources and
selected packages with `scripts/check-artifact.py` for private data, this
machine's home directory and generated rig state. Only the home-directory
check applies to vendored dependencies. The script builds the vendored
archive offline with an empty Cargo home unless given `--no-build-check`.
When signing, it exports the public
certificate and verifies the detached signature against the requested primary
fingerprint, including signatures made by its signing subkeys. Check the
certificate's identities before publication. It does not install, tag, push or upload.

The Arch build image needs makepkg and the PKGBUILD's dependencies. This one works:

```bash
podman build -t localhost/owlery-arch-build - <<'EOF'
FROM docker.io/library/archlinux:base-devel
RUN pacman -Syu --noconfirm --needed cairo dbus glib2 glibc graphene gtk4 \
  hicolor-icon-theme libgcc openssh openssl rust python git
EOF
OWLERY_ARCH_IMAGE=localhost/owlery-arch-build scripts/release.sh VERSION --out DIR --sign KEY --arch --flatpak
```

To publish, wait for CI to pass on the release commit before signing. Tag the commit the
source archive was built from (`git get-tar-commit-id` prints it), upload every file from
the output directory to a draft release, download them again and compare. Publish the
release, then the staged site, because the beta guide sends people to the fingerprint on
the home page. A later commit that only changes `site/` does not need a new build.

To bump the version, change `[workspace.package] version`, the PKGBUILD's `pkgver`
(and reset `pkgrel=1`), add a `<release>` to
`crates/owlery-gtk/data/io.owlery.Owlery.metainfo.xml`, and run `cargo build` to update
`Cargo.lock`. At release, `sha256sums` in the PKGBUILD comes from `SHA256SUMS`.

Signing is tested with a throwaway key, never the real one:

```bash
export GNUPGHOME=$(mktemp -d); chmod 700 "$GNUPGHOME"
gpg --batch --passphrase '' --quick-gen-key "Test <test@example.invalid>" ed25519 sign never
scripts/release.sh 0.1.0 --out /tmp/rel --sign test@example.invalid
```

Real releases are signed with the Owlery Releases key for hello@owlery.io. Its
fingerprint is on [owlery.io](https://owlery.io/#release-key).

### The Flatpak

`packaging/flatpak/io.owlery.Owlery.yml` builds on GNOME 51 with the rust-stable extension
from the vendored tarball, with the network off. To build and install it from HEAD (a
clean tree; commit first):

```bash
flatpak install --user flathub org.flatpak.Builder org.gnome.Sdk//51 \
  org.gnome.Platform//51 org.freedesktop.Sdk.Extension.rust-stable//26.08   # once
packaging/flatpak/build-local.sh [DIR] [--bundle] [--no-install]
```

The Builder's wrapper always uses `~/.local/share/flatpak`, whatever
`FLATPAK_USER_DIR` says. For an SDK installed elsewhere, put a `flatpak-builder`
script on `PATH` that runs the Builder with `--command=flatpak-builder`, and give
the Builder that directory with `flatpak override`.

`org.flatpak.Builder` is itself sandboxed, with its own `/tmp`, so the script shares the
work directory with it explicitly. The manifest passes `flatpak-builder-lint manifest`.
The metainfo references two 1440×810 screenshots in `site/screenshots/`.
The imported bundle's catalogue still lacks the screenshots and their OSTree
mirrors. Publish the assets with the site, rebuild the catalogue and rerun
`flatpak-builder-lint repo` before a Flathub submission.

The daemon is started by the window or CLI through the Flatpak portal, not by D-Bus
activation (`docs/ARCHITECTURE.md`, "Who starts the daemon"). Under Flatpak, ssh is the
**runtime's** OpenSSH 10.x, not the host's: `/etc/ssh/ssh_config` is the runtime's, and a
`ProxyCommand` or `Match exec` that runs a host-only program will not find it. Settings and
state live in `~/.var/app/io.owlery.Owlery/`, separate from a native install.

Permissions, each justified in the manifest: Wayland with X11 fallback, network,
`--filesystem=host` (files anywhere, `~/.ssh/known_hosts` writable), `ssh-auth`, the
Secret Service, and owning `io.owlery.Daemon`. `--filesystem=host` is the widest choice
and is not yet agreed for Flathub.

Verified 2026-12-08 on a private session bus: the CLI
started the daemon through the portal; the daemon outlived the CLI; a `2>&1` pipe through
the CLI finished; 5 MiB went up and back byte-identical against the rig; a killed daemon
was started again by the next command; the window rendered the connect sheet and started
the daemon, which kept the bus name after the window's instance was killed.
On 2026-12-22 the installed bundle passed the first-transfer window test and
imported a native FileZilla profile. The keyring and `ssh-agent` through
`--socket=ssh-auth` remain unverified in Flatpak.
To test with the rig, give the app `OWLERY_SSH_CONFIG` with
`flatpak override --user --env=...` and `--reset` it afterwards.

### The site

`site/` holds the static pages, styles, fonts and screenshots.
`python3 scripts/stage-site.py target/launch-preview/site` writes the release variant into a
fresh directory without changing those pages. See [`site/README.md`](../site/README.md).

## Parallel-work hazards

Each of these produces failures that look exactly like real regressions. Check all three
before believing a rig or e2e failure:

1. **`spike/rig/setup.sh` binds 2222/2121/2122 unconditionally.** A second checkout
   running it — a git worktree, say — takes the ports *and regenerates the SFTP host
   key*, so the first checkout's `known_hosts` stops matching and every rig test fails
   with a connect error that looks nothing like the cause. `pgrep -af "sshd -f"` says whose
   config is listening.
2. **The uitests use the real session bus, and so does your installed service.**
   The *cargo* tests no longer do: since 2026-11-21 every daemon the e2e, limits and
   reconnect suites start has a private `dbus-daemon` of its own
   (`owlery_testkit::bus::PrivateBus`, no service activation, removed on drop), and
   the test talks to it by address. Before that, the tests reached their daemon by
   well-known name on the desktop bus, so with `owlery-daemon.service` running a plain
   `cargo test` drove the *user's* daemon. Nine e2e automations ("Scheduled test",
   "Watched test", "Guard upload false") sat in a developer's real `automations.json`,
   added on at least three days and retried every minute.
   **The uitests still need the name free**: they drive the real app, which talks to
   whatever owns `io.owlery.Daemon`, and a service that knows nothing of the rig's
   ssh config fails every transfer with "Could not resolve hostname spike-direct".
   `preflight.sh` refuses to start while anything owns the name, so run
   `systemctl --user stop owlery-daemon` first and start it again afterwards.
3. **A rig test that writes into the sandbox *root* breaks its neighbor.**
   `direct_connection_lists_the_sandbox` asserts the root's contents exactly, on purpose;
   tests in a binary run in parallel. Anything needing a file uses `uploads/`.

## Conventions

- **Comments and commit messages explain *why*.** What changed is in the diff; record the
  trade-off, and what was ruled out. This is the house style throughout — match it.
- Every source file carries `SPDX-License-Identifier: GPL-3.0-or-later`. New files should
  too. `rustfmt.toml` pins the defaults (`max_width = 100`); the workspace forbids
  `unsafe_code` and warns on `todo!` and `dbg!`.
- Facts carry sources and dates; anything unconfirmed is flagged **UNVERIFIED**.
- **Update the docs in the same commit as the change that dated them.** A stale
  instruction is worse than a missing one.
- **Review a feature with fresh eyes after building it.** The edit and sync reviews each
  found real bugs (six and five) that were not findable by reading the code that had just
  been written.
- **Test the shape the user has, not the shape the harness finds convenient.** Every e2e
  test set `OWLERY_SSH_CONFIG`, because a rig needs one — and that variable is exactly what
  made the daemon pass `ssh -F`, which is the one shape that could not fail. The suite was
  green for two weeks while the installed daemon could not transfer to any host
  (2026-09-16). When every test configures something the same way, that setting is
  untested, and it is untested in whichever direction the tests do not use. Ask of any
  harness: *what does this always do that a user never does?*
- **A CI-only failure is evidence, not a flake.** CI is a differently-scheduled machine,
  which is its value: two clean gate runs here said nothing about a race that only loses on
  a slower disk. Before calling one flaky, **isolate the primitive and measure it** — the
  `tokio` buffered-write bug could not be reproduced in fifty local runs of the test under
  load, and took seconds to prove once written as two thousand write-drop-read cycles
  (1995 failures). Reproducing the *bug* can be hard when reproducing the *mechanism* is
  easy.
- **When a tool blames a file, look at what the tool sees, not what `ls` says.** The daemon
  reported `Bad owner or permissions` on a file that is root-owned and 644 to anyone who
  checks — and was `nobody`-owned inside the sandbox the daemon runs in. An error naming a
  path correctly can still be about something other than that path's contents.
  `/proc/<pid>/root`, or `systemd-run --user -p <the same directives> stat`, shows the view
  that actually matters.

## Gotchas that cost real time

- **`hyprctl dispatch` no longer parses on recent Hyprland; the dispatchers are Lua.** A line
  like `hyprctl dispatch resizeactive exact 1000 960` is not refused with a non-zero exit
  — it prints a Lua *parse* error and succeeds, so a script redirecting to `/dev/null`
  cannot tell it from having worked, and the window keeps the size it had. Two full uitest
  runs were spent reading that as "the drag missed the handle". Go through the repl, as
  `vmouse.py` already did: `hyprctl repl "return hl.dispatch(hl.dsp.window.resize({exact =
  true, x = 1000, y = 1000}))"`. `hl.dsp` lists what exists.
- **A `GtkPaned` claims the pointer sequence when a press lands on its handle**, and a
  claim cancels every other gesture in the chain. So a `GestureClick` added to the paned to
  catch the end of a drag is cancelled by the drag itself and its `released` never runs.
  Anything that needs to know where a divider came to rest watches `notify::position` and
  waits for the moves to stop — and then has to tell a person's drag from a layout's
  clamping, which `browser::restore_queue_height` does by ignoring any change that arrives
  while the paned's own height is changing.
- **`GtkPaned::set_position(-1)` means "no position set", not "as far as it goes".** The
  property's minimum is -1, so any negative number computed from a saved size becomes
  *unset* and the paned falls back to its natural layout — which for the queue is its
  smallest. Clamp to zero before handing it over.
- **A scrolled window's `max_content_height` is a request, not a cap on its allocation, and
  a `GtkBox` gives spare height only to a child that expands.** A scroller with neither
  `vexpand` nor an expanding sibling sits at its request inside however much room it was
  given, and the difference is painted in the container's background — a blank strip that
  looks like a drawing bug and is a layout one.

- **`openssh-sftp-client` panics closing a dead session — but only with its `openssh`
  feature.** `Arc::try_unwrap(session).unwrap()` (`src/sftp.rs:337`, present through
  0.15.11, fixed in 0.15.12) runs only for sessions made by `Sftp::from_session`. Owlery
  turned that feature off when it moved to spawning `ssh` itself and calling `Sftp::new`, so
  the daemon cannot reach it (checked 2026-11-02). The `tokio::spawn` around `close()` stays
  as a harmless guard. We fixed it upstream: openssh-rust/openssh-sftp-client#214 (opened
  2026-11-02, merged 2026-11-04, released in 0.15.12), with a regression test. Owlery has
  required 0.15.12 since 2026-11-21.
- **A connect hang only shows on a multi-thread runtime.** `openssh-sftp-client` before
  0.15.9 (#190) never returned from `Sftp::new` when ssh exited before the version exchange,
  but only under a multi-thread tokio runtime, which is what the daemon runs. A
  `#[tokio::test]` is current-thread by default, and there the same code returned at once,
  so `connecting_to_an_unknown_alias_is_a_connect_error` passed on 0.15.8 with or without
  the workaround it was meant to prove. It runs multi-thread now. A test about a hang has to
  run where the hang happens.
- **SFTP's rename replaces the destination, silently and atomically.**
  `openssh-sftp-client`'s `Fs::rename` uses the `posix-rename` extension where the server
  offers it — which is an atomic *replace*. So the obvious one-line implementation of
  "rename this file" destroys whatever is already called that, by the route that never
  asks. `Transport::rename` checks the destination including dangling links.
  For regular files on a server with the hardlink extension it creates the new
  link first and then unlinks the original. Never undo a possibly successful
  unlink by removing the new name after a lost reply. Directory renames and
  servers without hardlink retain a check/rename race. Uploads require hardlink
  for new files and posix-rename for replacements.
- **`SSH_FXP_RMDIR` refusing a non-empty directory is a feature, not a limitation.** It is
  what makes "expand the tree, deepest first" a plan the server checks rather than a rule
  nobody enforces. Do not work around it with a recursive delete.
- **Queue ids start at 1, because 0 is the wire's word for "already done".** Every method
  on `io.owlery.Files1`, and `History1.Undo`, answers with the job doing the work or `0`
  when it finished inline — D-Bus has no option type, and a second out-parameter for "was
  it queued" is one more thing that can disagree with the first. That contract is only
  true while no real job can be numbered zero, and it was not: the first job of a fresh
  queue got id 0, so the very first delete of a session reported itself finished while it
  sat queued.
- **An undo does not always need a kept version.** `recent_operations` used to strip
  `undoable` from any entry without a snapshot, which was right while every undo was a
  restore. A rename copies nothing aside because nothing needs copying — the file is still
  there under the other name — so the check turned "reversible for free" into "not
  reversible at all". `Entry::undo()` returns which *kind* of reversal it is; only
  `Restore` needs the store consulted.
- **The e2e harness must set `XDG_CONFIG_HOME`, not just `HOME`.** It set only `HOME` until
  2026-09-02, so every e2e run read the *developer's* real `~/.config/owlery/settings.json`
  — which is where the snapshot ceiling lives. A test asserting what gets kept was
  therefore asserting something about whoever ran it. Same trap the window's harness
  already documents, one crate over.
- **A snapshot must be taken before the rename, not after.** The transport commits by
  renaming the `.filepart` over the destination, so anything that reads the destination
  afterwards reads the *new* file — a snapshot taken there is a copy of what just replaced
  the thing you were trying to keep.
- **A sandbox may not take away the thing the program is for.** The daemon's whole job is
  writing files where the user asks, so every directive that narrows *where* it can write is
  a candidate bug. Four found this way, all in one unit: `ProtectHome=read-only` failed every
  download under `$HOME`; `ProtectSystem=strict` blocked `/tmp`, `/var/tmp`, `/mnt`, `/media`
  and `/srv` (now `full`, which still protects `/usr`, `/boot`, `/efi`); and `PrivateTmp=true`
  was the worst because it did not fail — a download to `/tmp` reported `done`, 2400000 of
  2400000 bytes, journalled as complete, and did not exist. Do not answer any of these by
  listing destinations in `ReadWritePaths=`; that list has no end.
- **Directives in the wrong section are ignored with a warning nobody reads.**
  `StartLimitIntervalSec`/`StartLimitBurst` sat in `[Service]` and belong in `[Unit]`, so the
  crash-loop guard was never in force — which is why a unit that could not start restarted for
  ever instead of giving up after five. `systemd-analyze --user verify <unit>` catches this in
  one line; run it on any unit change.
- **`ReadWritePaths=` permits a directory, it does not create one.** A path that is not there
  is a fatal `226/NAMESPACE` at startup, so `ReadWritePaths=%S/owlery` meant the daemon could
  not start on a machine that had never run it — which is every machine, once. `StateDirectory=`
  creates it with the right owner and mode, then grants it.
- **An import writes to the user's ssh_config, so it obeys the `known_hosts` rules.** Append,
  never rewrite; a name already there is skipped, never overwritten. Appending a `Host` block
  is safe because a `Host` line ends the previous block — appending an `Include` would *not*
  be, which is why the importer uses none. The block must begin with a newline: a config
  whose last line has no trailing newline is the common case, and `ssh` rejects the welded
  result outright ("terminating, 1 bad configuration options") rather than ignoring it.
- **A saved password is never imported.** FileZilla keeps them in plain text or base64. The
  guard is structural, not a rule to remember: `import::Site` has no field that could hold
  one, so no later edit can leak a password into a config file by accident.
- **A systemd user unit does not inherit your session's environment.** It gets the systemd
  user *manager's*, which typically has `DBUS_SESSION_BUS_ADDRESS` and `WAYLAND_DISPLAY` and
  no `SSH_AUTH_SOCK` — so agent auth works from a terminal and silently does not under the
  unit, surfacing as `Permission denied (publickey)` or a passphrase prompt for a key that
  was deliberately loaded. `agent::adopt()` takes the environment's value when there is one
  and otherwise looks in the conventional `$XDG_RUNTIME_DIR` places; both binaries call it
  and log what they found, because the failure is otherwise invisible.
- **Agent support is not a feature we implement, which is exactly why it needs a test.**
  `ssh(1)` does it; we only have to not get in the way. There is nothing in `src/` to break,
  so what breaks it is someone cleaning the spawn environment for tidiness.
  `owlery-transport/tests/agent.rs` deletes the private key from disk before connecting, so
  a pass cannot mean anything but the agent.
- **Test the daemon the way it ships, not from `target/debug`.** None of the four above is
  reachable from a test that spawns the binary directly: they are all properties of the unit.
  Install it, `systemctl --user enable --now`, and do one download, one upload and one password
  prompt before believing anything about packaging.
- **`ssh` has exactly one hook for asking anything: `SSH_ASKPASS`.** It runs that program
  with the prompt as an argument and reads one line of stdout. `SSH_ASKPASS_REQUIRE=force`
  is what makes it do so without a display; without it a GUI process falls back to the
  compiled-in `/usr/lib/ssh/ssh-askpass` and fails.
- **`gtk-application-prefer-dark-theme` is not the desktop's preference.** It is a hint an
  *application* sets to ask GTK for a dark variant; nothing on the desktop writes it, and
  GTK4 does not feed the portal into it. Watching it meant "match the desktop" resolved to
  light on every machine, for a month, unnoticed — the unit tests all passed because they
  test what to do with a preference, not where it comes from. Measured: a desktop
  answering `color-scheme = 1` with `gtk-theme-name = Adwaita-dark`, GTK still reporting
  `false`. The signal is `org.freedesktop.portal.Settings.Read("org.freedesktop.appearance",
  "color-scheme")` — 0 no preference, 1 dark, 2 light — read in `appearance.rs`.
- **The portal boxes its value more than once.** `Read` returns `v`, and the reference
  implementation answers this key as a variant *containing a variant* containing the
  number. Unwrapping a fixed number of layers works against whichever implementation was
  tested and silently reads nothing against the other, which falls back to a guess rather
  than failing. `scheme_of` follows the nesting instead of counting it.
- **zbus caches D-Bus properties client-side.** A count exposed as a property went stale the
  moment it mattered, because nothing emitted `PropertiesChanged`. Anything that changes
  without a signal should be a method.
- **`cargo clippy` does not produce a binary.** A UI test run straight after a clippy pass
  exercises the *previous* build, which cost a confusing round of debugging a fix that was
  already correct.
- **A dropped `tokio::fs::File` does not reliably write what you gave it.** It buffers, and
  dropping one flushes on a background task — a promise about the file that is true
  eventually and false when somebody looks. Measured: write three bytes, drop without
  flushing, read the file back, two thousand times — **1995 reads saw an empty file**; with
  an explicit `flush().await` first, none did. In a transfer loop this hides, because the
  next `await` on the network usually gives the queued write time to land; it surfaces on a
  machine that schedules differently, which is why it was CI that saw it and not the gate
  (2026-09-16). `http_store`'s download flushed on the cancelled path and on success, and
  not on the two `Verify` returns, so a short download kept a `.filepart` holding whatever
  had happened to reach disk. **Flush on the way out, once, not at each `return`** — the
  SFTP and FTP arms already did, by `sync_all`ing after the loop and before the length
  check. That part file is the record of what arrived and its length is the offset a resume
  asks the server to continue from.
- **A systemd *user* unit gets a user namespace, and root-owned files become
  `nobody` inside it.** An unprivileged user manager cannot bind-mount, so
  `ProtectSystem=`, `ProtectKernelTunables=` and the rest of the `Protect*` family are
  implemented with `CLONE_NEWUSER`. uid 0 has no mapping there, so every root-owned file
  stats as 65534 — same inode, same mode, different owner. That broke **every** connection
  the daemon made: OpenSSH refuses a config file owned by neither root nor you, the
  `/etc/ssh/ssh_config.d/*.conf` drop-ins are root-owned, and the refusal happens while
  parsing config, before a hostname is looked at. The message is
  `Bad owner or permissions on /etc/ssh/ssh_config.d/…`, naming a file that is a
  perfectly ordinary root-owned 644 to anyone who goes and looks (2026-09-16).
  `ssh_config.rs` has the full account. Three things to take from it:
  - **The check only applies to the config ssh went looking for**, so passing `-F`
    explicitly avoids it.
  - **`-F` also skips `/etc/ssh/ssh_config` entirely**, and an `Include` of it is
    permission-checked like the search was. That is why the system config now reaches
    ssh through a private mirror (2026-12-09).
  - The fastest way to see a sandbox's real view of a file is
  `systemd-run --user -p ProtectSystem=full /usr/bin/stat -c '%U:%G %a' <path>`, which
  prints `nobody:nobody` where `ls` prints `root:root`.
- **A test that always passes the flag cannot see the bug in not passing it.** Every e2e
  test set `OWLERY_SSH_CONFIG`, which makes the daemon pass `-F`; the common case has no
  such variable and passed no `-F`, and that was the broken one. The suite was green for
  two weeks while the installed daemon could not transfer a byte to any host.
  `a_transfer_works_with_no_owlery_ssh_config_at_all` is the missing shape, and it was
  confirmed to fail against the old behaviour before being kept.
- **A second `owlery` does not start; it hands off to the first.** `GtkApplication` holds a
  well-known name, so launching the binary again while a window is open activates *that*
  window and exits. Rebuild, relaunch, screenshot, and you have photographed the old build
  — with no error anywhere to say so. It reads exactly like a fix that did not take
  (2026-09-16). `pkill -f 'target/debug/owlery$'` first, and check the window's pid against
  the process you just started.
- **`tracing`'s pretty format puts ANSI escapes around every `=`.** So a UI test grepping
  its log for `from=1 to=0` silently never matches, and the script reports the feature dead
  when the line is right there. Strip them first
  (`sed -r 's/\x1b\[[0-9;]*m//g'`) and grep the stripped copy — `tabreorder.sh` does.
  A check that cannot match is the same failure as a check that cannot fail, one sign
  flipped.
- **GTK4 windows do not close on Escape by themselves.** Every dialog needs a key
  controller for it, or the key everyone tries does nothing and the dialog feels stuck.
- **A plain `gtk4::Window` takes its app_id from the program name**, not the application id,
  so a dialog built that way arrives as a stranger: it does not group with the app and
  window rules for it do not match. Use `ApplicationWindow` with `transient_for`.
- **`Sftp::new` does not notice that ssh has died.** It waits for a protocol greeting, so a
  child that exits immediately — an unresolvable hostname prints one line and goes — hangs
  until somebody else's timeout. Race the handshake against `child.wait()`; the daemon
  otherwise sits on a job in `running` for thirty seconds with nothing to show for it.
- **Drain ssh's stderr continuously, not on failure.** A pipe nobody reads fills, and ssh
  then blocks mid-connect: a hang instead of an error. It is also the only place the
  *reason* exists — SFTP can report that the subsystem never started and nothing more.
- **`spike/rig/setup.sh` binds port 2222 unconditionally, and there is only one.** A second
  checkout — a git worktree, say — running it takes the port *and regenerates the host key*,
  so the first checkout's `known_hosts` stops matching and every rig test fails with a
  connect error that looks nothing like the cause. Check `pgrep -af "sshd -f"` for whose
  config is actually listening before believing a rig failure. Same for the FTP rig on
  2121/2122.
- **The daemon's tests each get a private session bus** (`owlery_testkit::bus`), so
  they no longer collide with another checkout's suite or with the installed service,
  and the old "31 of 35 fail, each one reads as a regression" failure is gone. They
  still share the one sshd on 2222 and its sandbox, which is why the `BUS` mutex still
  serializes them within a binary; two checkouts' suites at once can still race on the
  sandbox. The keyring unit tests in `keyring.rs` use the desktop's real Secret Service
  on purpose, with `.invalid` host names. They are not daemon tests and need no bus of
  their own.
- **`zbus`'s `Builder::name()` does not enforce a single instance** — it queues and keeps
  running. Use `request_name_with_flags(DoNotQueue)` and check the reply.
- **OpenSSH 9.8+ `PerSourcePenalties`** punishes connect-then-disconnect without
  authenticating. A per-test liveness probe got the suite banned by its own fixture; probe
  once per binary, and the rig disables the feature.
- **Errors hide their cause, and their cause is often unreadable.** `TransportError`'s
  Display is only ever a summary ("could not connect to X"), and the cause underneath is
  frequently a library talking to itself — `Sftp server reported error kind PermDenied, msg:
  Err Message: Permission denied, Language Tag:`. So there are **two** renderings and they
  have different readers: `plain()` is the sentence a person acts on and belongs on screen,
  in a queue row and in the journal; `describe()` walks the whole chain and belongs in the
  log. Show one, record the other — never neither, and never the wrong one.
- **Classify errors by downcasting, never by reading a message.** A server's SFTP `ErrMsg` is
  free text chosen by whichever sftp-server answered and carries an RFC-1766 language tag
  because it is allowed to be in another language; ssh's stderr is version-fragile the same
  way. `TransportError::reason()` downcasts to the typed status code, which is why there is
  no `DirectoryNotEmpty` — OpenSSH answers a non-empty `RMDIR` with the catch-all `Failure`,
  so the sentence hedges in words rather than a type claiming to know.
- **`ssh-keyscan` is the wrong tool** for host keys: it ignores `ssh_config` and cannot
  traverse a `ProxyJump`. Use `ssh` with `PreferredAuthentications=none`.
- **`GtkListBox` activates a row on a *single click*.** Every `row-activated` handler in
  this window does something the user has to mean — transfer a file, cancel a job, undo an
  operation, open a connection — so the default meant clicking a file to see what it was
  uploaded it, and clicking a history line to read it put the old file back. The keyboard
  could never surface this: activation there is Enter, and Enter is deliberate. Use
  `keys::deliberate_activation` on every list.
- **GTK silently drops a CSS declaration whose colour token does not exist.** No failure,
  no useful log — one element quietly renders wrong. `@text_high` and `@surface` (the
  palette says `text_hi` and `bg_raised`) shipped a drag icon with invisible text. Guarded
  now by `the_stylesheet_only_names_colours_the_theme_defines`, which checks every `@token`
  in `style.css` against what `define_colors` emits.
- **`suggested` and `accept` are exclusive, not additive.** `suggested` is the filled
  default and `accept` is the danger outline. A button wearing both came out *filled* for
  the destructive case, which is the one rule the host-key alarm and the conflict dialog
  both exist to keep.
- **GTK draws a check or radio mark with a themed image**, so setting only the colour left
  an amber ring round a platform-blue dot. `background-image: none` is the load-bearing
  line — and it is only visible once the theme can be switched on demand.
  **Write the rule unscoped.** That fix lived under `.settings` for two weeks, and the next
  screen to grow a radio — the connect sheet's first-run question — came up in Adwaita blue
  (2026-09-16). A correction to a platform default is not a property of one screen, and a
  rule each new screen has to remember is a rule one of them will forget; this is the same
  shape as the entry focus ring, which was fixed once for the connect sheet and then needed
  fixing again for Rename, New folder and Go to folder. Scope only what is genuinely a
  tuning for one screen — the settings dialog's tighter focus offset, and nothing else.
- **A GTK pane redraw moves the focus before you can ask about it.** Removing the focused
  row makes GTK hand focus to the next focusable widget — in a pane, the header's "back to
  the connect sheet" button. Capture "did this widget have focus" *before* tearing the rows
  down; asked afterwards it always answers no.
- **A test harness must override `XDG_CONFIG_HOME`, not just `HOME`.** It is exported in a
  desktop session, so setting only `HOME` sends the app's config writes to the developer's
  real `~/.config`.
- **`GApplication::run_with_args` needs argv[0].** We parse our own arguments before GTK
  sees them (it would reject the host alias as an unknown option), but handing it an empty
  slice makes `run` return immediately without ever firing `activate` — which looks
  exactly like a window that failed to open, with no error anywhere. Pass `&["owlery"]`.
- **`grab_focus()` before the widget is in a window does nothing, silently.** Widgets are
  built detached and attached with `set_child` afterwards, so focus has to be taken on the
  `map` signal instead.
- **A recursive walk needs three guards, not one.** A visited set of canonical paths (so
  `a -> .` terminates), a depth cap (a bind mount can cycle with no path repeating), and an
  entry cap (selecting `/` is one keystroke away, and a walk with no ceiling is a window
  that never comes back holding the SFTP session).
- **`Include` is scoped like any other ssh_config directive.** One inside `Host prod` is
  processed only when connecting to `prod`, so following it unconditionally lists hosts
  `ssh` will not resolve — they appear in the sheet and then fail for a reason nothing on
  screen explains. Followed only at top level or inside a block matching `*`.
- **Adwaita's entry focus ring needs three answers.** It sets both a border colour and an
  outline, on `:focus-within` rather than `:focus`, so overriding one leaves GTK's blue
  around the most important control on the screen. **Attach the fix to the widget, not to
  the screen:** it was written once for the connect sheet's `entry.address` and the prompt
  dialog never got it, so Rename, New folder and Go to folder all drew Adwaita's blue for
  months. `entry.prompt` is that same rule, and any new entry needs one of the two classes.
- **Tab owns the whole cycle, both directions.** Left to GTK there was no way to reach the
  other pane at all; leaving *Shift*+Tab to GTK was tried next and is no better — focus
  never leaves the list, so "back, then space" silently enqueued eight duplicate transfers
  instead of reaching a button. Both directions are claimed by an `EventControllerKey`, and
  the cycle is local pane → remote pane → queue. Ctrl/Alt variants still propagate.
- **`Box::set_homogeneous` counts every child, separators included.** Two panes with a
  `Separator` between them became three equal thirds. The divider is a CSS `border-left` on
  the second pane so the two panes really are half each — which is the "peers" invariant
  made literal, and it broke visibly the moment one pane's header grew a filter chip.
- **A borderless button that can hold focus must show it.** The per-job controls have no
  border by design, so without an explicit `:focus` outline a keyboard user has no way to
  know what a press will hit.
- **A window on the test workspace will steal focus and invalidate a UI test.** Synthetic
  keystrokes go to whatever the compositor focused, not to the app under test. Assert
  `hyprctl activewindow` is `io.owlery.Owlery` before sending any.
- **A `ProgressBar`'s `progress` node needs a real `min-width`.** GTK 4.22 measures it a
  couple of pixels short and warns "GtkGizmo (progress) reported min width -1" on every
  redraw of a running transfer. 0, 1 and 2 all warn; 8px is quiet. Bisected — removing the
  rules entirely also silences it, so it is ours, not the toolkit's.
- **A D-Bus signal that is declared is not a signal that is sent.** `QueueChanged` sat on
  the interface from the start and was never emitted, so a client could subscribe
  and wait for ever with nothing distinguishing that from a quiet queue. Both writers now
  poke a shared `Notify` after persisting and `main` does the emitting; `tests/e2e.rs`
  asserts the signals actually arrive.
- **`set_state(Failed)` on its own asks for an infinite retry.** The engine requeues any
  failure with attempts left, and the attempt count is bumped by `fail()` — so a path that
  sets `Failed` directly leaves it at zero *and* records no backoff deadline, which is a
  tight loop rather than a slow one. The half-done move re-uploaded and re-failed every
  five milliseconds; the e2e test for it only ever passed by catching the job in the
  millisecond it was `failed`. `Queue::give_up` is the way to fail something retrying
  cannot fix.
- **"Failed" and "gave up" are the same word until the daemon says otherwise.** A job
  sitting in `Failed` between backoffs is already on its way back to `Queued`, so anything
  summarising a run off the state alone announces losses the engine is in the middle of
  fixing. `MAX_ATTEMPTS` therefore lives in `queue.rs` behind `Job::will_be_retried()` and
  crosses the bus as `JobView::will_retry` — a window deriving it from the attempt count
  would be holding a copy of a policy it does not own, and the copy would be wrong the day
  the policy changed.
- **Anything measured in bytes per second is untestable against loopback.** The rig's
  2.4 MB file arrives in a fraction of a second, which is less than the meter's 750 ms
  minimum span, so a speed test against it asserts nothing — and would have passed while
  reporting `None` for ever. `Chaos::throttle` exists for this: it paces the payload
  direction *before* the write, not after, because sleeping afterwards delivers the whole
  chunk at wire speed and then idles, which a reader that already has what it wanted never
  notices.
- **A rate that survives a restart is a lie, so it is `#[serde(skip)]` and not merely
  never written.** Every other field on `Job` is state a restart must recover; this is the
  one it must forget. Same for leaving `Running` — cleared in `set_state` rather than at
  the five call sites that could each forget, or a paused row keeps drawing 8 MB/s for
  work the user stopped.
- **Pacing a transfer has to hand the runtime back, and in slices.** `Progress` is a
  synchronous `FnMut` — making it async would change `Transport` for every arm — so a speed
  limit blocks. `tokio::task::block_in_place` (guarded by a `RuntimeFlavor` check, since it
  panics on a current-thread runtime) is what lets the *reporter* keep running, and the
  reporter is what sets the stop flag; without it a paused transfer keeps going until its
  sleep ends. The sleep is also sliced at 25 ms, or a job queued behind an 8 KiB/s transfer
  cannot start for eight seconds. Both halves are mutation-proved by
  `a_paced_transfer_still_lets_go_when_it_is_paused`.
- **A token bucket must not bank an idle gap.** A plain one accumulates while nothing moves,
  so ten seconds spent connecting buys ten seconds of unpaced bytes afterwards — the user
  set a cap and watches it be ignored exactly when the transfer starts. Credit is clamped to
  a quarter-second burst.
- **Sample a rate on a timer, not on the transfer's progress callback.** It is the only
  difference between a stall reading as zero and a stall holding the last good speed for
  ever: a transfer that has stopped feeding bytes still gets sampled, with the same count,
  until the window contains nothing but standing still. An exponential average weighted by
  arrival gets this exactly backwards.
- **`bytes_total` is unknown until asked for.** The engine used to learn a file's size only
  when the transfer finished, so no running download could ever draw a progress bar.
  `Transport::size_of` exists to be called before the bytes move.
- **`ListBox::grab_focus()` is not enough to make the arrow keys work.** It leaves the box
  holding focus with no row cursor: the selection highlight appears and Down does nothing.
  Focus the *row* (`row_at_index(0)` then `grab_focus`). And do it after the rows exist —
  a `map` handler on the list runs while it is still empty.
- **`set_default_size` does not resize an already-mapped window.** The pane inherits the
  host-key card's surface, so it came up letterbox-thin. Set `min_content_*` on the
  scroller instead and let the natural size be right.
- **`GtkStack` moves the keyboard when it switches pages.** If the page it is leaving holds
  focus, it puts focus on the *first focusable widget* of the page it is showing — after
  that page has mapped and after the page's own map handlers have chosen. For a host-key
  card that is Cancel, so Space on a freshly restored tab went back to the connect sheet.
  `tabs::activate` takes focus out of the old page before switching, so the stack does
  nothing, and restores per-tab focus itself.
- **A reused dialog reuses its rule, silently.** Ctrl+G borrowed the rename prompt and
  with it `check_name`, which forbids a slash — so "go to folder" refused every folder, the
  Go button was dead and Enter did nothing, and `navigate.sh` never noticed because it only
  ever typed `~`. A validation rule has to be the *purpose's* (`Purpose::check`), not the
  dialog's. When a uitest types a realistic value and the dialog will not close, suspect
  the check before the keystrokes.
- **A selectable `GtkLabel` joins the focus chain.** Two selectable fingerprints ahead of
  the buttons meant Tab from the top landed on a label, and the first keyboard-driven run
  of the alarm typed its confirmation into nothing. Selectable labels get
  `set_focusable(false)` — mouse-selectable, out of the tab order.
- **An ordering rule for a parallel queue must be the serial engine's rule and no stricter.**
  The first version held every operation until everything ahead had *finished*, which
  sounded safer and broke two e2e tests: a rename queued to undo a failed rename waited out
  retries that could never succeed, and every operation behind a folder that refuses to go
  stood still for the whole backoff. The serial loop had always walked past a paused job and
  a job waiting out its backoff. `Queue::next_runnable` blocks only on jobs ahead that are
  queued or running; `queue.rs` says why. Claiming is `Queue::claim_next`, one lock, because
  with several workers "find it" and "mark it running" as two lock acquisitions is two
  workers on one job.
- **A memory-hard KDF must run off the async threads and outside the secrets lock.** argon2id
  at the standard cost takes most of a second on purpose; done under `Inner`'s mutex it
  stalls every other host's prompt, and on a tokio worker it stalls every transfer's
  progress reporting. `secrets::open_vault` derives in `spawn_blocking` between two lock
  acquisitions.
- **`GApplication` forwards a second launch, and without `HANDLES_COMMAND_LINE` it forwards
  nothing but "activate".** `owlery prod` while the window was open reached the running
  instance and opened whatever the *first* launch had been given, because the host lived in
  a closure captured at startup. The flag hands the primary the real argv; `cli.rs` parses
  it in whichever process turns out to be primary, and help and usage errors are answered
  in the launching process before GTK is involved, because that is the terminal the user
  typed into.
- **A walk that can be stopped must check the flag where the time goes.** Once per
  directory listing, not once per file: over SFTP the file entries arrive in one round trip
  and the next listing is the next wait, so a check between files stops nothing sooner and
  a check that only happened per file would sit through a whole listing after Esc.
- **An incomplete measurement must not be able to print a complete-looking number.** `Halt`
  is a value the cell and the sentence both match on, so "stopped" and "capped" render as
  `≥` by construction; a walk that returned a string would have let the number through.
- **`Tab::show` clears the hooks of the screen it replaces — so register yours after it.**
  The drop-on-tab hook was set and then `show` was called, and the feature shipped dead
  with every unit test green: `drag::onto_tab` is tested to the letter and no test can
  notice that nothing calls it. Only a real pointer found it (`tabdrop.sh`). `on_close` was
  already on the right side of the call; `on_drop` now sits beside it.
- **A re-listing the user did not ask for must not talk over the status line.** The pane
  re-lists itself when a job lands in it, and that wrote "6 items in …" over the
  remembered-answer notice within the second a small transfer took — the sentence that
  exists so a remembered answer is never silent was silent every time. `Pane::refreshing`
  marks that listing; `render` then keeps the selection and says nothing.
- **A walk knows a file's size from its parent's listing, and a selected file has no
  parent in the walk.** So the remote walk reported the files the user picked with no size
  and no date, and the conflict dialog said "0 B replacing 14 B" for a 14-byte file.
  `transfer_plan::with_listing_facts` joins the walk's top-level files to the pane's own
  listing; a `stat` per file would have cost the round trip the walk exists to avoid and
  still not known the date.
- **Native viewport focus scrolling did not reveal complete controls.** Settings now
  uses `dialog::follow_focus`, which observes the actual window focus and reveals the
  allocated Entry/SpinButton around an internal GtkText. It disables the competing native
  scroll handler, uses weak references, and converts viewport coordinates to adjustment
  coordinates. The real-window test fails with the previous native handler and passes
  with varied viewport heights and scale; the Automations dialog uses the same helper.
- **A destination check before streaming is stale by commit time.** Guarded transfers
  stage first and recheck the final destination before committing, taking the snapshot
  beside that commit. Remote additions use atomic SFTP hard links and fail closed if the
  server lacks the extension. Remote replacements still have a short check/rename RPC
  gap: SFTP has no compare-and-swap; do not describe it as a fully atomic condition.
  Private remote upload stages are persisted for resume. Cancellation can
  defer cleanup until the engine next connects to that host. Cleanup must
  never guess at paths. Downloads checkpoint a private directory on the
  destination filesystem before writing. Retries verify its recorded
  identity and can resume a matching partial.
  Leave unrecorded directories from older versions alone.
- **A natural height that fits at 100% does not fit at 125%.** Settings was 1379 logical
  pixels tall, fine on a 1440-pixel monitor and off the bottom of the same monitor scaled
  1.25 — "Done" included. A dialog body that can grow scrolls inside a `ScrolledWindow`
  bounded by `dialog::room_for_content`, which asks the monitor the dialog is on.
- **`GtkListBox` selection lives on the rows, so a redraw discards it.** Measuring a folder
  redrew the pane and left the cursor on `..`. `draw` now reads the selected names before
  the teardown — the same ordering trick as the focus check beside it — and reselects them.
- **A button in a card's body inherits the card's heading size.** The footer's buttons are
  styled by `.footer button`; the vault's two buttons sit in the Settings body and came out
  twice the size of "Done". Any button outside a footer needs a class with the footer
  button's rule — `vault-action` is the one there is.
- **A tokio `Handle` is how a screen reaches the daemon.** `settings::present` took only the
  parent window and could only write a file; anything that asks the daemon a question
  needs the handle the browser and the sheet already carry, so it takes one now.
- **OpenSSL's message is not a sentence.** A refused FTPS certificate reached the screen as
  `error:0A000086:SSL routines:tls_post_process_server_certificate:…`, because `plain()`
  rendered every `Connect` failure as the whole chain — right for ssh, whose words *are* a
  sentence, wrong for a TLS library. `Reason::Certificate` is classified by downcasting to
  `suppaftp::FtpError::SecureError` (never by reading the string), and the sentence is ours.
- **The failure card was worded for host keys.** "Could not check the host key for …" over
  an FTP address sends people looking for a key that does not exist;
  `hostkey_view::failure_words` picks the words by arm.
- **FileZilla's `<Protocol>` is its own enum, and 5 is not 6.** `ServerProtocol` in
  FileZilla's `src/include/server.h` runs `FTP`=0, `SFTP`=1, `HTTP`=2, `FTPS`(implicit)=3,
  `FTPES`(explicit)=4, `HTTPS`=5, `INSECURE_FTP`=6, `S3`=7 — byte-identical from 3.24 to
  3.71, under a comment forbidding any renumbering, and stored in `sitemanager.xml` as the
  bare integer with no name beside it. `filezilla_kind` had 5 as insecure FTP, so a site
  the user had deliberately set to *plain FTP* was reported as "protocol 6" and an HTTPS
  site was reported as plain FTP. Verify against the enum, never against what the numbers
  look like they ought to be.
- **Ask the dates before the sizes when deciding which way a copy goes.** A size difference
  is *proof* two files differ where a date is only evidence, so answering "the sizes differ"
  looks like the rigorous choice — and it turns a destination that is both newer and a
  different size into a ticked row that overwrites somebody's more recent work. The size
  answers "do these differ"; only the date answers "which way should this go", and a sync
  is only ever asking the second. `sync::verdict`.
- **A uitest coordinate measured from a dialog's top breaks when the dialog grows, and
  nothing says so.** `conflict.sh` and `settings.sh` had both been failing for weeks —
  the conflict dialog gained a comparison line under every tick, and Settings grew sections
  until its body scrolled. Neither is in the gate, so neither failure was seen until
  somebody ran the suite. Footers are anchored to the dialog's *bottom* now. If a uitest has
  not been run lately, do not assume it passes.
- **`rm -rf "$UP"/*` does not match dotfiles.** Every uitest cleaned the rig's uploads that
  way, so a `.git` left there by one script survived every later "clean", drew a row in both
  panes and shifted every row index in the next script — which then failed on a feature that
  worked. They remove and remake the directory now.
- **The keyboard lands in the *remote* pane on connect.** Every uitest that drives a pane
  has to know this, and the first version of `edit.sh` assumed the local one — so it drove
  the whole sequence a pane out of step and reported a feature that was working perfectly
  as broken. Tab from the remote pane reaches the local one while the queue is empty, since
  an empty panel is not a stop in the cycle.
- **A uitest that greps the log for a sentence that only reaches the status line passes
  whenever nothing happened.** `edit.sh` shipped with one, which is `preflight.sh`'s own
  lesson repeated in a script written after it. If an assertion is about the app *refusing*
  something, the refusal has to be observable — `edit_selection` logs its refusal for
  exactly this reason.
- **A walk's silence is read as a statement by anything that mirrors.** "No entries under
  this folder in the source" and "we could not look inside this folder" are the same shape
  in a `Vec<Found>` and opposite instructions: the first means delete the destination's
  copies, the second means do not touch them. So both `Browsable::walk` arms report a
  directory they cannot list as a **leaf** — the remote one always did, the local one
  emitted an empty directory until 2026-09-06 — and `sync::blocked_by_ancestor` turns a
  leaf into a refusal. A source directory with the wrong permissions would otherwise have
  emptied its opposite number on the server, silently. Absence is *not* the trigger: a
  folder simply not on the source is exactly what a mirror deletes.
- **A capped walk returns an error, not a short list, and a mirror's safety rests on that.**
  Everything a truncation hid looks like a file the source has not got, and a mirror deletes
  it — and the delete guard cannot catch it, because a plan removing a tenth of the
  destination is an ordinary plan. Both `Browsable::walk` arms turn `MAX_WALK_ENTRIES` into
  `Err`; making either return partial results would break a feature two files away.
- **An exclusion protects, it does not merely skip, and it protects a subtree.** A mirror
  asked to leave out `.env` must not delete the `.env` on the destination — otherwise the
  pattern that was supposed to save the file is the reason it went. A pattern *with a
  slash* has to match every prefix of the path too: matching only the whole `rel` held
  `build/x` and then deleted `build/x/y`, under a dialog promising the opposite. And a
  folder holding anything spared is dropped from the plan to a fixpoint, because
  `SSH_FXP_RMDIR` refusing it is the right refusal in the wrong place — a plan listing a
  step it can already know cannot succeed is one the user cannot read.
- **A guard that fires on the ordinary case gets clicked through.** The mirror-delete guard
  is above half the destination *and* at least three deletions: below three the list itself
  is the warning, because a person can read three rows. The one guard with no floor is
  "the source is empty", where the shape is the evidence rather than the count — that is
  the wrong-path mirror, and it is the accident this whole feature is shaped around.
- **A give-up in the daemon is not a stop unless the thing that queued it agrees.**
  `Queue::give_up` correctly refuses to retry a save whose precondition failed — and the
  edit loop then queued the identical save on its next poll, once a second, for ever. Each
  attempt was a *fresh* job, so `MAX_ATTEMPTS` never applied across them and `queue.json`
  grew without bound. The same shape as the `set_state(Failed)` gotcha below, one process
  outwards. `Session::refused` is the fix: the exact `Seen` that failed is not offered
  again until the file moves — the whole `Seen` and not the digest, so that pressing Ctrl+S
  again (same bytes, new mtime) is the retry a person actually performs.
- **"The job left the queue" and "the job failed" are different answers, and one of them is
  a lie.** After a failure the server still has what it had; after a vanished job — Clear
  finished landing between the save and the next poll — nobody knows what it has. Reading
  the second as the first leaves the agreed digest pointing at a version that may already
  have been replaced, so the *next* save reports that somebody changed the file while the
  user was editing. That somebody is the user. `Outcome::Unknown` stops the session instead.
- **An id that names a directory must not restart at 1.** Edit sessions are not persisted
  and their working copies deliberately are, so a daemon restart handed the next Ctrl+E an
  id whose directory already held somebody's unsent work — and a session's first act is to
  download the server's copy over it. `Edits::resuming` seeds past the highest orphan, and
  `begin` skips any id whose directory exists.
- **An editor does not write a file the way a program does.** Most save by writing a temp
  file and renaming it over the target, which kills an inotify watch on the file and shows
  up as nothing at all on the second save; the rest write in place, in chunks, and often
  write a file that has not changed at all (`:w` on an untouched buffer). So `edit.rs`
  compares a digest rather than reacting to an event, and waits for the file to be stable
  for a whole poll before sending anything. Every one of those is a case a "watch the file
  and upload on write" implementation gets wrong.
- **What is hashed and what is uploaded have to be the same bytes.** A save stages through
  a copy (`Session::outbound`) for this. Without it, a second Ctrl+S in the second between
  a save being decided and the engine reading the file uploads the *second* version under
  the *first* one's digest — so the next save reports the server as changed by somebody
  else, when the somebody was them. It also stops an editor rewriting the file while the
  engine reads it, and makes a resumed retry mean what it says instead of splicing two
  versions together.
- **A stored host string is not a display string.** `ftps://owlery@127.0.0.1:2122` is the
  key; `connect_view::shown_host` is what the tab, the pane header and the password prompt
  show (`owlery@127.0.0.1`). Anything that puts a host on screen goes through it.

- **A key handler's catch-all can make the code below it unreachable.** The pane's handler
  dispatches through `Keymap::pressed` and returned `Proceed` for anything it did not
  recognise — under a comment saying the fixed keys were "matched above and never seen
  here". Only Tab is matched above. Escape and Backspace are *bound actions*
  (`ClearFilter`, `GoUp`), so they arrive through the lookup, hit the catch-all, and return
  before the blocks below can run. Those blocks had cleared the pane filter and gone up a
  directory, in code that read exactly like working code, for as long as they had existed.
  Before adding a fall-through to a handler that dispatches on the keymap, ask what the
  keymap actually answers for the keys you believe it ignores —
  `keymap::tests::a_pane_is_the_thing_that_must_handle_escape_and_backspace` asks it for
  these two.
- **A new build does nothing while a window is open.** `owlery` is single-instance: a second
  one hands its arguments to the running window and exits, which is what makes `owlery
  <host>` from a second terminal open a tab and a drop on the icon work. It also means that
  installing a binary and launching it tests the *old* one, silently — the feature looks
  simply absent. `readlink /proc/<pid>/exe` says `(deleted)` when the running window is a
  binary that has since been replaced, which is the quickest way to tell. Quit the window
  before testing a build.
- **A widget rebuilt on a timer cannot be clicked.** GTK emits `clicked` only when the press
  and the release land on the same widget. The queue panel redraws at the engine's progress
  cadence — four times a second during a transfer — and used to destroy every row and build
  new ones each time, so the button under the pointer was replaced between press and
  release. The X on a running transfer did nothing at all, and so did every other row's,
  because one running job redraws the whole list. `render_queue` now compares a `JobShape`
  (id, state, whether there is a bar) and writes into the existing widgets when it is
  unchanged. Nothing outside could have caught this: the handler was right, the daemon's
  `Cancel` was right, both were tested, and no test presses a button. If you redraw a list
  on a timer, redraw the text and not the widgets.
- **`grab_focus` does not scroll a row into view.** GTK scrolls to the focus widget when
  focus moves *inside an already-focused scroller*. Selecting a row while the keyboard is
  somewhere else highlights it correctly and leaves it off screen. Scroll explicitly, from
  an idle — the rows were rebuilt a moment earlier and have no allocation yet, so
  measuring now scrolls to the top every time (`browser::scroll_into_view`,
  `dialog::follow_focus`).
- **gdk-pixbuf sniffs a short prefix to recognise SVG.** An SPDX header long enough to push
  `<svg>` past it makes the icon fail to load with "Couldn't recognize the image file
  format" while every system icon still works. Keep `<?xml?>` and `<svg>` adjacent and put
  the commentary inside the root element.
- **Synthetic X11 clicks do not activate GTK4 widgets.** XTEST `ButtonPress`/`ButtonRelease`
  produce hover and nothing else, which is why `scripts/uitest/` drives a real virtual
  pointer through `/dev/uinput`. On a seat where logind's `uaccess` ACL has not granted
  that device (a stock Linux Mint install, for one), the uitests cannot run at all and
  there is no synthetic substitute — keys can be faked, clicks cannot.
- **A window will not tile below its stated minimum, and `WM_NORMAL_HINTS` is where to look.**
  A minimum wider than half the screen means dragging to a side edge silently does nothing
  while dragging to the top still maximizes — which reads as "snapping is broken". Check
  `xprop -id <win> WM_NORMAL_HINTS` before blaming the compositor. Three things that cost
  real time when this was fixed, all of which look like the answer and are not:
  - **`set_min_content_width` on a scroller whose horizontal policy is `Never` does nothing.**
    GTK only consults it when a horizontal scrollbar may appear. This repo's docs blamed
    two such calls for the window's refusal to tile; setting them to 0 moved the minimum by
    zero pixels. Measure before believing an explanation, including one written here.
  - **A row of buttons reports the sum of their minimums.** The crumb row set a floor under
    each pane header, and `panes.set_homogeneous(true)` charged the wider pane's floor
    twice. A `ScrolledWindow` with `min_content_width(0)` and policy `External` around a
    variable-width row makes it ask for nothing and take what is left.
  - **`set_size_request` on the window is a permanent floor.** It is the only way to grow a
    window that is already mapped (`set_default_size` does nothing then), but left in place
    no setting can lower it. Request it and release it on the next idle.
- **A wrapping label's minimum width is its longest unbreakable word.** `window::text()`
  sets `set_wrap(true)`, so any label built with it that is later handed a *path* or an
  error string — neither contains spaces — silently raises the window's minimum. The same
  window measured 1000 px in a shallow directory and 1260 four levels deep, which means a
  tiled window would be pushed wider by the WM and lose its tile when the user navigated.
  `set_wrap(false)` plus `EllipsizeMode::End` on anything that displays a path.

- **A Rust binary records where it was built.** Every panic message and `tracing` call site
  carries its source path, and for a dependency that path is under `$CARGO_HOME`. The first
  package built here had the builder's home directory in all four binaries, about 480 times
  in the window and the daemon. The PKGBUILD puts Cargo's home inside `$srcdir`, passes
  `--remap-path-prefix=$srcdir=/usr/src/owlery`, and `package()` refuses a binary that
  still contains `$HOME/` or `$srcdir/`. Any other packaging format needs the same three.
- **Check the package metadata too.** On 2026-12-22 a local Arch build under
  a home directory passed the binary checks but `.BUILDINFO` recorded the
  path in both `builddir` and `startdir`. Use a fresh directory under
  `/tmp` for local builds. Extract the package with `bsdtar` and run
  `python3 scripts/check-artifact.py` on the whole extraction, including
  dotfiles. Use the isolated build described under Releases for distribution.
- **A PKGBUILD `check()` that moves `$HOME` loses Cargo and rustup with it.** Both default
  to directories under `$HOME`, so `cargo test --frozen` then finds an empty registry and
  says `no matching package named ...`. Pin `CARGO_HOME` and `RUSTUP_HOME` first.
- **`Pending` on `io.owlery.Queue1` is a property, not a method.** `busctl call ... Pending`
  answers "Unknown method"; `List` is the cheap call that proves the daemon is there.
- **Look inside the job's staging directory when checking a partial.**
  The fresh-install checks look for `.owlery-download-*/file.filepart` on
  download and `.owlery-upload-*.filepart` on upload. After the restart
  they check the final bytes and verify the partial is gone.


## Additional protocol and workflow checks

The CLI live check is `./scripts/test-cli.sh` (fresh binaries, private session bus).
Set `OWLERY_TEST_HTTPD` to an Apache `httpd` (with `mod_dav`, `mod_dav_fs`) to add the
ranged-upload WebDAV tests, which WsgiDAV cannot run because it refuses partial PUTs; an
Arch package extracted into a scratch folder works without installing it. Set
`OWLERY_TEST_S3_UNGUARDED=1` with `OWLERY_TEST_S3`/`OWLERY_TEST_S3_SECRET` pointing at a
Garage node to check multipart signing against a server that verifies SigV4 and enforces
no conditions (the commit must refuse there).
HTTP transport checks use `python crates/owlery-transport/tests/http_fixture.py` in a
venv containing `moto[server]`, `wsgidav` and `cheroot`; the ordinary gate skips these
without fixture endpoints. The fixture runner also accepts a command, including
`python scripts/uitest/http_ui.py` for real-window protocol checks. Serialize live
rig and normal-session-bus UI work. Automations, bandwidth, bridge and server copies
have dedicated scripts in `scripts/uitest/`; see that directory's README.


## CI isolation and publication checks

GitHub Actions builds on an ephemeral `ubuntu-24.04` runner with read-only
repository permissions and checkout credential persistence disabled. Tests use a
private D-Bus session. Never register a self-hosted runner for this repository: a pull
request could propose a workflow that targets it.

`python3 scripts/test-publication.py` tests the publication scanner in CI.
Run `python3 scripts/check-publication.py` locally before publishing. See
`SECURITY.md` for its scope and limits.
