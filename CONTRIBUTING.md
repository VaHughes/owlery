# Contributing to Owlery

Owlery is a trustworthy, native SFTP client for Linux. It is **free, GPL-3.0-or-later, and has no
revenue model** — the point is that people use it. That also means contributors are the
only way this project gets built beyond one person's spare hours.

**Status: public beta.** See the [beta guide](BETA.md) for what works and what to expect.

## What Owlery promises, and what a change must not break

These are not preferences. They are the reason the project exists, and a change that
breaks one will be declined however good it is otherwise:

- **No telemetry. No accounts. No nagging. No ads.** Structural, not policy.
- **SFTP basics are never gated** behind anything.
- **Credentials never touch disk in plain text.** The OS keyring, or — on a desktop with
  no Secret Service — a vault encrypted under a master password (`vault.rs`: argon2id
  and XChaCha20-Poly1305). Never a plain file. Nothing is stored at all unless the
  user ticks the box, which is off by default.
- **We read and write OpenSSH's own files** — `~/.ssh/config`, `known_hosts` — rather
  than keeping a private parallel universe of hosts. If a user's `ProxyJump` works in
  `ssh`, it works here.
- **A host-key change is loud, and nothing is sent before the user decides.**

## Getting set up

System packages (names are Arch; adjust for your distro):

```
gtk4  openssh  openssl
```

Use a Rust toolchain of **1.92 or newer** (the workspace `rust-version`).
Install Python 3 to run `scripts/gate.sh`, the local SFTP fixtures and the
desktop tests in `scripts/uitest/`. The FTP test server also uses a Python
virtual environment created by `spike/rig/setup.sh`. Building and running the
app itself requires no Python installation.

No libsecret: the OS keyring is reached over the Secret Service D-Bus API, so there is
nothing to link against. At runtime you need a Secret Service *provider* (gnome-keyring,
KWallet) only if you want Owlery to remember a password — everything else works without one.

Then:

```bash
./scripts/gate.sh    # publication scan, fmt, clippy -D warnings, tests, the palette check
```

That script is CI's build job. CI also checks the Rust 1.92 floor and the RustSec
advisory database (`deny.toml`), which the gate does not.

Some tests need local servers. `./spike/rig/setup.sh` starts SFTP on 127.0.0.1:2222, and
FTP and FTPS on 2121 and 2122, with their own throwaway keys and config — it touches nothing in your real
`~/.ssh`. Tests skip themselves (passing, with a reason) when it is not running, so a
clean `git clone` is green without it.

**Those ports are singletons.** `setup.sh` binds them unconditionally, so running it from a
second checkout — a git worktree, say — takes them *and regenerates the host key*, and the
first checkout's rig tests then fail with connect errors that look nothing like the cause.
`pgrep -af "sshd -f"` says whose config is actually listening. The daemon's own tests do
not have this problem with the bus: each test daemon runs on a private `dbus-daemon`
(`owlery_testkit::bus`), so it never meets your installed service or another checkout's.

**Start the rig before you believe a green gate.** Without it roughly thirty tests skip,
including every transfer, move, delete, rename and undo end to end — so "all green" covers
both "everything passed" and "the half that needs a server did not run". `gate.sh` prints
which of the two it is.

`owlery-testkit` builds on that rig with a proxy that can **cut a live connection**, which
is how the mid-file resume claim is actually tested rather than asserted.

`scripts/uitest/` drives the real window — a virtual pointer built on `/dev/uinput` for
drag-and-drop, synthetic keys for the rest. It is deliberately outside the gate: it needs
Hyprland, write access to `/dev/uinput` (which logind's `uaccess` ACL already grants the
logged-in user) and a desktop nobody else is touching. Run it when you change anything the
mouse or the keyboard reaches. Every script refuses to start without the rig, without the
tools, or against a build older than the sources — `cargo clippy` produces no binary, so a
run straight after one exercises the *previous* build. They also refuse when something
already owns `io.owlery.Daemon`, which on a machine with Owlery installed is your own
service: the window comes up, the panes fill, and every transfer fails against a daemon
that never heard of the test rig. `systemctl --user stop owlery-daemon` first.
`scripts/uitest/README.md` lists the bugs it has caught that no headless test could —
starting with a single click on a file row uploading the file.

## Architecture invariants

Seventeen rules that are cheap to hold and expensive to restore. Each is enforced by CI, by the
type system, or by a test. `docs/ARCHITECTURE.md` and the module docs explain them in more depth:

1. **No literal hex colour outside `crates/owlery-theme/src/palette.rs`.** CI fails on it,
   in `.rs` **and** `.css`. Colour reaches widgets as a token so that "match the desktop
   theme" stays a small feature instead of becoming a refactor across every widget.
2. **`Semantic` colours — `danger` and `ok` — are never sourced from a theme backend.**
   They carry safety meaning. A washed-out desktop palette must not be able to repaint the
   host-key alarm into something reassuring.
3. **Policy lives outside the widget code.** What a screen says and what the user is
   allowed to do about it is decided in a pure module and tested without a display —
   `hostkey_view`, `browse_view`, `queue_view`, `files_view`, `owlery-daemon::sync_plan`, `edit_view`, and a
   dozen more; they are the bulk of the GTK crate. The widget modules only
   render it — what a delete confirmation says, and which files it warns cannot be put
   back, is a unit test rather than something to check by eye. A
   `match` on a verdict inside widget code has escaped from the wrong side of that seam.
4. **The window never transfers a byte.** It asks the daemon over D-Bus and watches. This
   is what makes closing the window mid-transfer harmless; doing the work in-process "just
   this once" quietly removes the property the daemon exists for.
5. **The daemon is the credential authority; the window only asks the human.** Both
   processes run `ssh`, so two copies of a password would mean two prompts per host and two
   places to leak it. `owlery-askpass` always asks the daemon. Nothing is stored
   unless the user ticks the box, which is off by default, and the prompt's wording
   changes to match the choice. There are two stores, chosen in Settings — the keyring and
   the vault — and a vault question travels through the same `SecretNeeded` signal under a
   reserved tag, so nothing downstream learns a second mechanism. **FTP widens this in one
   measured way**: it has no `SSH_ASKPASS`, so the daemon's engine asks for an FTP password
   itself. The daemon manages credentials and the window displays its questions.
   A retry must leave the saved copy intact unless the user chooses to change it.
6. **Replacement needs consent and follows the retention setting.** Check the
   destination before queuing and again at commit. Honor the user's conflict
   choice. Keep the prior version within the configured limit and refuse if
   keeping it fails. Never offer Undo without a way to restore the file.
7. **The two panes are peers.** One widget over one `Entry` type in one order, differing
   only in the source behind the `Browsable` trait. It is what lets the transfer rule be
   stated once — a file goes to the other pane's current directory — in both directions.
8. **A directory is expanded into files, never queued as one job.** One job per file is
   what makes per-item progress, resume, retry and cancel work at all — for a delete as
   much as a transfer, which is why nothing the user owns is ever removed recursively.
   Recursive cleanup only removes daemon-created scratch: edit copies after proving
   the server has their contents, and staging for discarded server-copy plans.
   Anything recursive on a path the user chose is a bug.
   `remove_dir` refuses a directory that is not empty, so a plan whose order is wrong
   fails loudly instead of taking the contents with it.
9. **A move removes its source in the daemon, after the destination commits.** Never in
   the window, and never before the rename: a move whose second half lived in the UI loses
   the file if the window closes between the halves. It is a flag on the transfer rather
   than an operation of its own, so the staging, verification and conflict question are
   not written twice. Verify the committed bytes and the original's identity
   before removal. If the result is uncertain, ask for review and preserve
   recovery information. Never automatically repeat a possible removal.
10. **Nothing is destroyed without being kept, on either side.** A delete copies the file
   into the snapshot store *before* removing it — which for a remote file means fetching
   it, so a remote delete is a queued job with a progress bar rather than a call that
   returns. Above the ceiling nothing is kept and the confirmation **names** the files it
   is about to lose rather than counting them.
11. **Local operations run inline; remote ones are queued.** The daemon's ssh sessions
   live in the engine and the queue is how work reaches them, so queueing earns a remote
   delete the same retry, cancel and progress a transfer gets — while a local one, which
   finishes in microseconds, would gain only a stale row. Both are journalled: the safety
   promise must not depend on which pane the file was in.
12. **We enumerate host names; `ssh` resolves them.** Owlery reads `ssh_config` only to
   list `Host` names, because nothing else will and the connect sheet needs them. What a
   name means always comes from `ssh -G`.
13. **Transport goes through the `Transport` trait.** We spawn the system `ssh` rather than
   reimplementing SSH, which is why `ssh_config` and `ProxyJump` work for free and why the
   SFTP arm owns no crypto. The trait is `#[async_trait]` so it stays dyn-compatible — the
   daemon picks an arm at runtime. Keep the seam.

   **"We own no crypto" is true of the SFTP arm and no longer of the project**, and the exceptions are argued in the code rather than assumed. The FTPS arm links a TLS
   stack (`ftp.rs`), because there is no ubiquitous `ftps(1)` to spawn — so the choice was
   link TLS or ship only the unencrypted half of a legacy protocol; it uses `native-tls`,
   which on Linux is OpenSSL reading the distro's trust store, precisely so we are still
   not choosing users' trust anchors. And `vault.rs` links argon2id and XChaCha20-Poly1305
   to seal the optional master-password vault, because a machine with no keyring has
   nothing that will hold a password for us and the alternative is plaintext. S3/WebDAV additionally use native TLS and S3 SigV4 in `http_store.rs`.
   **Do not extend these implementations to the SFTP arm.** Read `protocol-notes.md`
   for the conditional-write and non-recursive mutation requirements.
14. **`known_hosts` is the user's file, not ours.** We append, never rewrite or reorder, and
   we match OpenSSH's format exactly — including hashed entries. If our behaviour and
   OpenSSH's ever differ, OpenSSH is right; `tests/known_hosts_vs_openssh.rs` enforces that
   against freshly generated keys on every run. The same rule governs the two config files
   the window writes — `bookmarks.json` and `settings.json`: one that will not parse is
   loaded read-only and never written over, because starting empty and then saving would
   destroy everything the user had over a misplaced comma.
15. **Never commit a partial file.** Verify the stage and its identity before
   publishing. A matching byte count alone cannot detect a stale resumed
   prefix. Record intent durably before the final request and keep a review
   notice if a reply is lost. See [the architecture invariants](docs/ARCHITECTURE.md#architecture-invariants).
16. **A file open in an editor is watched by the daemon, never by the window.** Same rule
   as #4 and for the same reason: a watch that died with the window would mean "you closed
   the file browser, and your last three saves silently did not reach the server". The save
   back is an ordinary transfer, which is how it inherits the kept copy, the journal and
   the retries without any of them being written a second time. Idle remote checks offer
   recovery into a fresh copy; they never replace a file held by an external editor.
17. **Saved sync jobs belong to the daemon.** `automation.rs` owns schedules, local-tree
   watching, persisted baselines and immutable upload copies. Its plans come from
   `sync_plan`, the same pure module the interactive dialog uses. Additive SFTP jobs need
   explicit consent for replacements, retain destination-change guards through staging,
   and report held files. An incomplete walk must never become a partial plan.

## Where help is most useful

Start with the open issues. Useful work includes protocol interoperability, reliability
and packaging. SMB is deferred (see `protocol-notes.md`). An app that drops a
20,000-file transfer once has lost, however good it looks, so a bug found in the core is
worth more here than a feature.

## House style

- **Comments explain why, not what.** Record the trade-off or the thing that bit you.
  A comment that restates the code is noise; one that says "`ReadDir` is `!Unpin`, pin it"
  saves the next person an hour.
- **Commit messages do the same.** What changed is in the diff. Say why, and say what you
  ruled out.
- Facts in docs carry a source and a date. Anything unconfirmed is marked **UNVERIFIED**.

## Licence

Owlery is `GPL-3.0-or-later`: free software you may redistribute and modify under the terms
of the **GNU General Public License as published by the Free Software Foundation, either
version 3 of the License, or (at your option) any later version**. The full text is in
[`LICENSE`](LICENSE).

**Contributions are accepted under the same terms.** There is no CLA and no copyright
assignment — you keep your copyright, and the project cannot be relicensed out from under
you. That is the point of copyleft here: with no revenue to protect, the licence exists so
contributions and forks can flow back, and so nobody can take the result closed.

Every source file carries `SPDX-License-Identifier: GPL-3.0-or-later`. New files should
too.

## Reporting a security issue

Do not open a public issue. Email **hello@owlery.io**. Owlery handles credentials and
talks to production servers, so this is taken seriously and you will get a reply.


S3 and WebDAV live tests use temporary loopback Moto and WsgiDAV servers. In a disposable
Python venv install `moto[server]`, `wsgidav` and `cheroot`, then run
`python crates/owlery-transport/tests/http_fixture.py`. The ordinary workspace gate
explicitly skips these tests when fixture endpoints are absent. CLI live checks are
`scripts/test-cli.sh`; real-window bridge, server-copy and HTTP checks live under
`scripts/uitest/`. Serialize tests that use the normal D-Bus name or desktop.
