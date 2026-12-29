# Architecture

How Owlery is put together, the decisions that are already made, and the invariants a
change must not break. How to build and test it is in `DEVELOPMENT.md`.

## What it is

**Owlery** is a trustworthy, native SFTP client for Linux, with FTP/FTPS, S3 and WebDAV arms.
Free, GPL-3.0-or-later, no revenue model. Rust + plain GTK4 (no libadwaita) via `gtk4-rs`,
Linux-only. Two processes: a **daemon** (`owlery-daemon`) that owns every transfer, the
queue, the journal, the snapshots undo restores from, and the credentials; and a **window**
(`owlery`) that asks the daemon over D-Bus and watches. The window never moves a byte.

**A tab is a whole window** — a local+remote pair with its own session — and every screen
is handed a `Tab` where it once took the window (`tabs.rs`); a screen that reaches for
`window.set_child` has gone round it.

## Layout

```
crates/owlery-transport   `system_ssh.rs`, the SFTP arm — we spawn `ssh` ourselves;
                          known_hosts; host-key verdicts; host enumeration; `address.rs`,
                          the one place a host string with a scheme is read; `ftp.rs`, the
                          legacy FTP/FTPS arm; `http_address.rs` and `http_store.rs`,
                          S3/WebDAV identities, TLS, signing and conditional writes;
                          `staging.rs` for opening and checking local partials,
                          `verify.rs` for streaming comparisons and `RemoteVersion`,
                          `agent.rs`, adopting an ssh-agent socket; `askpass.rs`;
                          `ssh_config.rs`, which `-F` every spawned ssh is given and why
                          it is always given one
crates/owlery-daemon      persistent queue, transfer engine, D-Bus, secrets + keyring,
                          the operation journal and the snapshots undo restores from,
                          `download_stage.rs` for private download directories,
                          `transfer_check.rs` for final file and version checks,
                          `rate.rs` (the measured speed of a running transfer),
                          `limit.rs` (per-site speed caps), `vault.rs` (the optional
                          master-password vault), `edit.rs` (files open in an editor,
                          and the saves going back)
                          + `owlery-askpass` (`src/bin/askpass.rs`), the helper ssh runs
                          to ask for a password; `data/owlery-daemon.service`, the
                          systemd user unit
crates/owlery-cli         terminal commands using shared saved profiles and daemon plans
crates/owlery-theme       palette tokens, contrast math, GTK CSS provider, desktop-theme
                          source
crates/owlery-settings    preferences and daily bandwidth schedules; the daemon obeys
crates/owlery-gtk         the window. `owlery` binary; connect sheet; host-key screen;
                          panes; queue and history panels; move/delete/rename/new-folder.
                          The pure, display-free decision modules are the bulk of it:
                          `browse_view` `files_view` `queue_view` `history_view`
                          `hostkey_view` `connect_view` `secret_view` `transfer_plan`
                          `compare` `path_bar` `sync_browse` `keymap` `import` `drag`
                          `bookmarks` `tabs_view` `conflict_view` `edit_view` `sync`
                          `measure` `inbox` `workspace` `hints_view` `properties`. `tabs.rs` is the
                          strip every screen lives in. `appearance.rs` watches both the light/dark
                          portal and the desktop's theme file. `cli.rs` parses argv
                          before GTK sees it. `style.css` is the stylesheet.
                          `data/io.owlery.Owlery.desktop` is the launcher entry and
                          `data/icons/hicolor/scalable/apps/` holds the app icon it names
crates/owlery-testkit     test fixtures: the rig, and a proxy (`chaos.rs`) that cuts and
                          throttles live connections
site/                     the owlery.io pages
spike/rig/setup.sh        the local SFTP, FTP and FTPS test servers
scripts/gate.sh           CI's build job, locally (CI also checks MSRV and advisories)
scripts/check-no-literal-hex.sh   the palette invariant, run by the gate
scripts/uitest/           drives the real window (pointer and keyboard); not in the gate
.github/workflows/ci.yml  build, MSRV and advisory jobs on ubuntu-24.04
```

The workspace layout is deliberate: the transport and theme layers are libraries with no
GTK dependency, so the daemon can link them without dragging in a UI toolkit.

The daemon also owns scheduled/watched sync (`automation`), the shared planner
(`sync_plan`), saved profiles (`profiles`), reviewed commands (`commands`), staged
server copies (`remote_copy`), version comparisons (`history_detail`), and the opt-in
agent endpoint (`bridge`). GTK's `bookmarks` and `sync` re-export the shared models;
the corresponding widget modules render controls without transferring bytes.

### D-Bus surface

The daemon owns the well-known name `io.owlery.Daemon` on the session bus (single instance,
`request_name_with_flags(DoNotQueue)`), and serves these interfaces:

| Interface | What it is for |
|---|---|
| `io.owlery.Queue1` | Enqueue, pause, resume, retry, cancel and remove jobs. `CancelPending` preserves terminal results and review notices. `QueueChanged` signals updates. |
| `io.owlery.Files1` | delete, remove folder, rename, new folder — local ones inline, remote ones queued; answers a job id or `0`. A move is `Queue1.EnqueueMove`, a flag on a transfer |
| `io.owlery.History1` | the journal, `Undo`, file versions and bounded text comparisons |
| `io.owlery.Secrets1` | Credential requests (`Ask`, `AskForJob`, `SecretNeeded`, `Pending`, `PendingQuestions`), answers and retries (`ProvideSecret`, `CancelSecret`, `CredentialUses`, `RetrySecret`, `ForgetSecret`, `Remembered`) and vault management (`VaultStatus`, `ChangeMasterPassword`, `RemoveVault`). Vault questions use `owlery:vault`. |
| `io.owlery.Edit1` | edit-in-place sessions: `Begin`, `End`, `List`, server-version recovery, `EditsChanged` signal |
| `io.owlery.Automation1` | saved scheduled and watched additive sync jobs |
| `io.owlery.Commands1` | saved profiles and reviewed single-use command plans |
| `io.owlery.Bridge1` | opt-in agent sharing, per-command approvals and audit |
| `io.owlery.RemoteCopy1` | prepare, review, execute, cancel and discard staged server copies |

The window's application id is `io.owlery.Owlery` (also the Flatpak app id the domain
backs).

**Who starts the daemon** depends on how Owlery was installed. From the Arch package, the
first call to the name D-Bus-activates `owlery-daemon.service`, so systemd's sandbox
applies and systemd restarts it after a crash. From `~/.local/bin`, the enabled user unit
starts it. In the Flatpak neither can happen: Flatpak exports activation files only for
names under the app ID. So the window's `bus::session()` and `owlery-cli` call
`owlery_daemon::sandbox::ensure_running`, which, only inside a Flatpak, asks the Flatpak
portal's `Spawn` to run the daemon in a sandbox instance of its own that outlives the
window. Consequences: no restart until something next asks for it, nothing at login (so
automations wait for a first use), and the daemon's log goes to `/dev/null`. Native and
Flatpak installs on one machine share the bus name but not their state directories, so
whichever daemon started first serves both; install one or the other.

## Decisions already made

| Decision | Why |
|---|---|
| **Free, no revenue model, GPL-3.0-or-later** | Adoption over income. Copyleft keeps forks and contributions open |
| **Rust + plain GTK4** (no libadwaita) via `gtk4-rs` | A native window, memory safety in the part that handles credentials, and one language across the daemon and the window. No libadwaita, because it does not allow the palette to follow the desktop |
| **Linux-only** | A port would be a UI rewrite, so treat it as a new project |
| SFTP first, with FTP/FTPS as a legacy checkbox | Most people with a choice should use SFTP. Some hosts offer no choice |
| Reliability before beauty | An app that loses one transfer has lost, however good it looks |
| Dual-pane and keyboard-first; single-pane is a setting | The first run **asks** which shape rather than assuming one |
| **Tabs are whole-window pairs**, not per-pane | Every dedicated transfer client switches both panes at once |
| **The window remembers its size and maximized state, never its position** (GTK 4 cannot place a window). Kept in state (`window.json`), not settings. On a compositor whose window states are noise (Hyprland), nothing is recorded | `window_size.rs` |
| Default theme: warm ink + lantern amber | `crates/owlery-theme/src/palette.rs` |
| MSRV 1.92 | gtk-rs 0.22 needs it |

Two things that were deliberately *not* built:

- **The Omarchy theme hook** is resolved as *unnecessary*, not unbuilt. The mechanism it
  would have been a fallback for exists (`appearance::watch_desktop_theme`, a
  `gio::FileMonitor`, no install step), and a hook must never be the mechanism we depend
  on. Shipping it would add a second path to the same repaint.
- **`color1`→danger / `color2`→ok** as a mapping from the desktop's theme is *wrong* and is not
  implemented. Invariant 2 forbids it, and the hypothetical is real: a theme with
  `color2 = "#921416"`, a red, would paint "verified host key" in the color of alarm.
  `color0`–`color15` are not parsed at all.

## Architecture invariants

These are enforced or explained; breaking one is a bug, not a style choice.

1. **No literal hex colour outside `crates/owlery-theme/src/palette.rs`.** CI fails on it,
   across `.rs` **and** `.css`. Colour reaches widgets as a token so "match the desktop
   theme" stays a small feature rather than a refactor of every widget.
2. **`Semantic` colours (`danger`, `ok`) are never sourced from a theme backend.** Enforced
   in the type system: `Semantic`'s only constructor is `for_background`. A washed-out
   desktop palette must not be able to repaint the host-key alarm into something
   reassuring.
3. **Policy never lives in widget code.** What a screen says, and what the user is allowed
   to do about it, is decided in a pure module that `cargo test` runs with no display —
   `hostkey_view`, `browse_view`, `queue_view` — and the widget modules render that and
   nothing else. Two of the host-key screen's properties are safety properties held this
   way: a revoked key's view contains no accept action at all, and a changed key's accept
   action carries a typed-confirmation gate that fails closed. Both are unit-tested;
   neither is a widget.
4. **The window never transfers a byte.** It asks `io.owlery.Daemon` and watches. That is
   the only reason closing the window mid-transfer is harmless, and it stops being true the
   moment the window does any of the work "just this once".

   **The consequence for testing, learned the hard way (2026-09-16):** both processes spawn
   `ssh`, and they do not spawn it into the same world. The window runs in the user's
   session; the daemon runs inside the unit's sandbox, which is a *user namespace* where
   root-owned files stat as `nobody`. So **connecting and browsing can work perfectly while
   every transfer fails**, and did — for two weeks, because a person checking that the app
   "works" opens it and looks at a listing. Nothing about a working window is evidence
   about the daemon. The only proof that the installed daemon can reach a server is a
   transfer completing through it.
5. **The daemon is the credential authority; the window only asks the human.** Both
   processes run `ssh`, so a design where each held its own copy of a password would prompt
   twice per host and keep the secret in two places. `owlery-askpass` always asks the
   daemon. **Saving credentials across sessions requires opting in**, and
   `secret_view` has a tested sentence for each outcome — the promise cannot drift from the
   behaviour without a test failing. Two stores, chosen in Settings: the keyring (default)
   and the vault (`vault.rs`, for desktops with no Secret Service). A vault question travels
   through the same `SecretNeeded` signal under the reserved tag `owlery:vault`, so
   `owlery-askpass` and the window's listener know nothing new. Tested rules: never a
   master-password prompt for a host the vault does not hold; one at a time; a refused or
   thrice-wrong unlock asks the host directly and keeps pending saves in memory only; the
   host's askers are answered before the vault is asked about, so a connection never waits
   on a convenience. **The FTP arm widens this in one measured way**: FTP has no
   `SSH_ASKPASS`, so the daemon's engine asks for an FTP password itself (through the same
   `SecretNeeded` signal, via `Deps::emitter`) and the window asks the daemon for one for
   its own browsing session (`Secrets1.Ask`, the call `owlery-askpass` makes). The daemon is
   sole credential store. The window displays the question and the answer
   passes through the transport's `FtpTarget` for the life of that session.
   **An answer belongs to the question it answered** (`secrets::slot`, 2026-11-21): the
   host's password, or one named local key's passphrase, and nothing else is ever answered
   from memory or a store. A one-time code or any prompt the daemon cannot place is asked
   every time and never kept. The cache used to be keyed by host alone, so a passphrase
   typed once answered the host's next password prompt, sending it to the server.
   The window records `CredentialUses` before connecting. `RetrySecret` can ask
   again if the counter advanced. It clears the host's in-memory answers for
   retry and leaves saved entries intact. Forgetting them is an explicit action.
   The window subscribes before fetching pending questions. It associates
   prompts with the daemon's unique bus owner so a replacement service can
   reuse an ID without inheriting the earlier dialog.
6. **The two panes are peers.** Same widget, same `Entry` values, same `listing_order`,
   differing only in where the listing came from (`Browsable`). That is what keeps the
   transfer rule statable once — a selection goes to *the other pane's current directory* —
   in both directions. Code that special-cases one side has broken the thing that makes the
   rule true.
7. **Replacement needs consent and follows the retention setting.** The
   conflict decision happens before queuing. A remembered choice can supply
   consent for later copies in that direction. The engine rechecks the
   destination before publishing the stage and keeps the previous version in
   `snapshot::Store` within the configured limit. Above that limit there is
   no Undo. **A copy that could not be made is a refusal**
   (`Kept::Failed`, 2026-11-21), never "nothing was there": an unreadable file, a full
   state directory or a fetch the link dropped used to read as "landed somewhere empty"
   and the replace went ahead. Every overwrite, delete and local undo refuses on it, and the
   sentence says how to opt out (a keep limit of 0).

   **A local commit has two halves** (`transfer_check.rs`, 2026-12-28).
   `prepare_download` hashes and keeps the old file with no lock held.
   `Prepared::publish` runs under the queue lock, checks that the file still has
   the device, inode, size and timestamps it had before hashing, then renames.
   A reviewed file of at most 16 MiB is also hashed again there. Never move
   unbounded hashing or copying back under the lock: every List and Cancel
   waits for it.
8. **A directory is expanded into files, never queued as one job.** `transfer_plan` turns a
   selection into the files inside it plus the directories they need, and `files_view`'s
   `delete_plan` does the same for a delete — files, then the directories deepest first.
   One job per file is what makes progress, resume, retry and cancel work per item; a
   directory job would be a black box with a single bar. **Nothing the user owns is ever
   removed recursively**, on either side, and `Transport::remove_dir` refuses a directory
   that is not empty — so a plan whose order is wrong fails loudly instead of taking the
   contents with it.

   Recursive cleanup is restricted to daemon-created scratch directories.
   `edit::Edits::end` removes a working copy only after proving the server holds the
   same bytes; unsent editor work keeps its directory and returns its path.
   `remote_copy::Copies::remove` discards a saved plan's private staging directory
   after refusing an actively copying plan and validating its generated ID. Neither
   cleanup may recurse through a source or destination path the user chose.
9. **A move removes its source in the daemon, after the destination commits.** Never in
   the window, and never before the rename: a move whose second half lived in the UI
   loses the file if the window closes between the halves, and one that unlinks early
   loses it outright. It is a flag on `Op::Transfer` rather than an op of its own,
   because the two share the staging, the verification, the conflict question and the
   retries — a separate path would be that written twice, and the copy that drifted
   would be the one that deletes something. The queue persists `MoveSource`
   across attempts. Before removal the engine compares the server bytes with
   the local file and checks the source identity again. For a download it also
   syncs the file and parent directory. A mismatch stops removal. If the final
   reply is lost, the job requires review because the server may have acted.
10. **Nothing is destroyed without being kept, on either side.** A delete copies the file
   into `snapshot::Store` *before* removing it — which for a remote file means downloading
   it, so a remote delete is a queued job with a progress bar and not a call that returns.
   Above the ceiling nothing is kept, and the confirmation **names the files** it is about
   to lose rather than counting them (`files_view::confirm`, unit-tested). The same
   `snapshot::Store` and the same journal as an overwrite, because "it never eats their
   work" has to be one promise and not two. A restore after deletion or an
   unconfirmed change needs a free name. A file that arrived there in the
   meantime must survive.
11. **Local operations run inline; remote ones are queued.** `io.owlery.Files1` splits by
   side and returns a job id or `0`. Not a workaround: the daemon's ssh sessions live in
   the engine and the queue is how work reaches them, so queueing is what gets a remote
   delete the same retry, cancel and progress as a transfer — while a local delete, which
   needs no connection, would only gain a queue row that was stale before it was drawn.
   Both are journalled, because the safety promise must not depend on which pane the file
   was in.
12. **We enumerate host names; `ssh` resolves them.** `hosts::aliases` reads `ssh_config`
   for `Host` lines and nothing else, because no ssh subcommand will list them and a
   connect sheet needs the list. Everything a name *means* comes from `ssh -G`
   (`hosts::resolve`). Reading a second field out of that file to decide anything is the
   line this must not cross. **Protocol URLs are read centrally**
   (`address.rs` and `http_address.rs`): FTP/FTPS, S3 and WebDAV, canonically
   spelled so one server is one string everywhere it is stored; anything without `://` is
   handed to `ssh` verbatim, so every alias already on disk keeps meaning what it meant.
   `ssh://` and `sftp://` are refused with a sentence rather than passed on as a host name.
   **`ssh_config.rs` does not interpret hosts either**, though it touches the same files.
   It passes the user's config by *path* (`-F`), and stats it for owner and mode the way
   OpenSSH does. Because `-F` also drops `/etc/ssh/ssh_config`, it mirrors the system config
   into a private 0600 folder under `$XDG_RUNTIME_DIR/owlery/ssh/` (2026-12-09). The only
   thing it reads in those files is `Include` lines, so it can copy each included file and
   point the copy's `Include` at it. ssh then applies its own rules to the same text, in the
   same order, so `ssh -G` resolves a host the same way with and without Owlery (a test
   checks that). Keepalive defaults come last, so any config that sets them wins. Naming the
   config is how the window and the daemon agree on which file defined a host. The module
   doc has the sandbox failure that made the difference visible, and the reason a plain
   `Include /etc/ssh/ssh_config` fails inside it.
13. **Transport goes through the `Transport` trait**, which is `#[async_trait]` so it stays
   dyn-compatible — the daemon picks an arm at runtime. We spawn the system `ssh`
   *ourselves* (`ssh -T -s <host> sftp`, pipes handed to `Sftp::new`) rather than
   reimplementing SSH or letting a crate choose the flags, so `ssh_config` and `ProxyJump`
   work for free, we own no crypto, and no dependency can decide which authentication
   methods our users are allowed. **"We own no crypto" is true of the SFTP arm and is no
   longer true of the crate**: the FTPS arm links a TLS stack, because there is no
   ubiquitous `ftps(1)` with a machine-readable interface to spawn — `lftp` and `curl` have
   output formats, not protocols — so the choice was link TLS or ship only the unencrypted
   half of a legacy protocol. It uses `native-tls`, which on Linux is OpenSSL reading the
   distro's trust store, precisely so that *we* are still not the ones choosing users' trust
   anchors. S3/WebDAV also use native TLS through reqwest in `http_store.rs`; S3 request
   signing is SigV4. These protocols never bypass system certificate verification.
   Do not extend these implementations to the SFTP arm. **And it is no longer true of the
   daemon either**: `vault.rs` links argon2id and XChaCha20-Poly1305 (RustCrypto, pure Rust)
   to seal the optional master-password vault. Invariant 13 was about the wire — no
   dependency of ours chooses ciphers or authentication methods for a user — and a local
   file that no system component will encrypt once there is no keyring is a different
   question; the alternative was plaintext. Bounded to
   `vault.rs`: a user on the keyring never runs it.
14. **`known_hosts` is the user's file.** Append, never rewrite or reorder. If our behaviour
   and OpenSSH's differ, OpenSSH is right — `tests/known_hosts_vs_openssh.rs` enforces that
   against freshly generated keys every run. **The verdict is reached over every file ssh
   reads** (`hostkey::known_hosts_files`: all of `UserKnownHostsFile` and
   `GlobalKnownHostsFile`), and a key is written to the first user file. Reading only that
   one made a key pinned in `/etc/ssh/ssh_known_hosts` or `known_hosts2` invisible, so a
   changed key there got the first-connect dialog instead of the alarm.
15. **Never commit a partial file, and never lie about the partial one.** Resume
   requires a matching source and a valid offset. The daemon persists its
   download directory and checks its identity on reuse. Verification reads
   compare bytes as they arrive. A quick reconnect for a new download can
   rely on the unchanged partial and the server's file information. SFTP and
   FTP can miss a change with the same size and timestamp. HTTP final requests
   must use the ETag of the version checked, even if a later HEAD sees another.

   `Queue::before_request` checks cancellation and durably records dispatch
   with any retained version before the final change. A failed save stops
   the operation. A proven refusal can clear dispatch. An ambiguous outcome
   requires review and survives a restart without automatic replay. The
   journal links recovery to a retained version when one exists.

   Success is the part file's real length, never a running count. Every way out of a download
   loop has to leave it holding what actually arrived — which means flushing on the failure
   paths, not only on success, because a buffered `tokio::fs::File` that is merely dropped
   flushes on a background task (`docs/DEVELOPMENT.md` has the measurement).
16. **A file open in an editor is watched by the daemon, never by the window.** The same
   rule as invariant 4 and for the same reason: a watch that dies with the window means
   "you closed the file browser, and your last three saves silently did not go to the
   server". So `edit.rs` holds the loop, the window launches the editor and draws the
   status, and the save back is an ordinary `Op::Transfer` — which is what gets it the
   snapshot, the journal, the retries and the undo without writing any of them twice.
   The one thing that save carries and no other does is `only_if_unchanged`: a digest the
   server's copy must still hash to. That check is exact rather than a size-and-mtime
   guess *because it is free* — the engine has already fetched the copy it is about to
   replace, in order to keep it. Where it has not (the user keeps nothing), the check
   fetches its own and throws it away, under its own ceiling: what is kept for an undo and
   what is read to answer a question are different limits, and only the first is the
   user's. Idle sessions also receive bounded remote checks (15-second interval,
   16 MiB ceiling, 10-second timeout). A conflict offers a fresh working copy and
   preserves every earlier editor path; a failed check does not authorize an overwrite.
   Ending a session hashes the working copy at that moment; deciding from the last poll
   deleted a save made inside the poll interval (2026-11-21).
17. **Automations are daemon-owned additive plans.** `automation.rs` owns intervals,
   debounced local-tree watching, saved jobs, upload digests and immutable source copies.
   `sync_plan` is shared with the interactive dialog through the GTK `sync` re-export.
   Replacements require explicit consent and keep their destination guard through staging.
   Missing destinations must still be missing; changed, uncertain and oversized copies
   are held for an interactive decision. A bounded walk failing must never become a
   successful partial plan. Automation does not delete destination-only files.
   An upload baseline is kept while the file exists on *either* side, so a file briefly
   missing locally still has its server edits held rather than replaced (2026-11-21).

## Things that changed under the project's own rules

Worth knowing because an older doc or comment may still state the earlier version:

- **Invariant 13 is qualified** (above): the FTPS arm links TLS and the vault links a KDF
  and an AEAD. The argument is in `ftp.rs`'s and `vault.rs`'s module docs.
- **`Entry` gained `modified`.** This is *not* a reversal of the no-MODIFIED-column
  decision, which was about a column; `browse_view`'s module doc says so. The properties
  dialog shows it for one file, which is the same distinction: a column blank on half the
  servers misleads, and one file asked about on purpose has room to say the server sent
  no time.
- **`JobRow` gained `outbound`.** The queue's progress widget says which way the bytes are
  going, so it needs the direction the detail line's arrow already had. `false` for an
  operation that moves none, on the same reasoning the arrow uses.
- **Typing in a pane selects; it no longer filters.** `browse_view::row_matches` is gone
  and `jump_target` replaces it. Changed from use: hiding every non-matching row meant a
  mistyped letter emptied the pane. Prefix rather than substring follows from selecting
  rather than hiding — see `jump_target`'s doc. Any older comment describing a pane filter
  is describing code that no longer exists.
- **The `openssh` crate is not used.** It hardcodes `BatchMode=yes` and a null
  stdin, which rules out every password-authenticated host, so `system_ssh.rs` spawns `ssh`
  itself.

## Breadth integration — 2026-09-09

- `http_address` owns canonical secret-free S3/WebDAV identities and six S3 presets.
  `http_store` owns streaming and conditional mutations. Read `protocol-notes.md` before
  changing semantics: S3 probes destination conditions, stages uploads above 16 MiB as
  resumable multipart uploads (objects to 5 TiB), and relays staged bytes during commit,
  in parts above 5 GiB; both relay legs obey the same host limiter and stop flag. WebDAV
  uploads above 16 MiB go in ranged chunks where a probe proves the server applies them.
  An upload removed from the queue while not running is recorded as `queue::Abandoned`
  and discarded by the engine at its next session to that host.
  `Transport::discard_partial_upload` is how a cancelled job removes what no listing
  shows (S3's unfinished parts); it is a no-op where the `.filepart` is visible.
  WebDAV collection DELETE and directory MOVE are intentionally refused.
- `Transport::list_dirs` preserves input order and individual errors with at most four
  concurrent listings. Browser and automation prefetch caches are bounded globally.
- `BandwidthSchedule` is a daily local-time window; enabled malformed schedules pause.
  `limit.rs` reevaluates active waits when caps or window state change. Never let timed
  caps relax a user's ordinary per-host cap, or let physical commit traffic bypass it.
- `AskForJob` connects queue cancellation to askpass. Each cancelled waiter is removed
  independently; shared prompts live while any caller remains. The GUI retires abandoned
  credential dialogs by polling pending IDs. Late answers must not populate the cache.
- Restoring a tab can skip a verdict card only after a fresh Trusted SSH verdict. A tab
  closed during verification must never resurrect when its asynchronous check returns.
- HTTP live tests require local Moto/WsgiDAV fixtures beyond the ordinary gate. Run
  `python crates/owlery-transport/tests/http_fixture.py` in a disposable fixture venv.
  That runner also accepts a command, e.g. `python scripts/uitest/http_ui.py`, for GUI checks.


## CLI and Agent Bridge (2026-09-09)

`owlery-daemon::profiles` is the shared saved-profile model and persistence layer;
GTK `bookmarks` re-exports it and retains the palette integration test. Do not
introduce a second bookmark JSON parser for command-line features.

`commands::Commands` prepares one-use plans, retaining the resolved Bookmark,
with 64 pending plans and a five-minute expiry. `Commands1` exposes JSON
Profiles/Prepare/Execute. The CLI confirms mutations and explicitly opts into
replacement. Copy/move use guarded queue transfers; guarded delete persists
`Job.delete_guard` before waking the engine. Delete verifies a retained snapshot
and a bounded fresh remote digest, then rechecks its canonical parent before
unlinking. No SFTP compare-and-swap exists for the final check/unlink RPC gap.
`commands::validate_host` examines parsed transport identities; string-prefix
plaintext checks are insufficient because schemes accept case and whitespace.

`bridge::Bridge` holds ephemeral opt-ins and HTTP sessions. `Bridge1` is the
trusted local D-Bus management API; none of Enable/Grant/Decide/Revoke appears
in MCP. The public HTTP tool waits for a per-command decision. Grants retain
immutable SFTP Bookmark roots, and command paths cannot traverse symlinks or
leave those roots. The loopback listener validates bearer/Origin/Host, bounds
request bodies to 64 KiB, requires MCP initialization, rejects reused IDs, and
limits grants/clients/pending requests to 32 each. Pending approvals expire in
three minutes. Its constructor never binds a socket or writes state.

Start `Bridge::run` only after claiming the daemon bus name. It recovers queued
audit records and records terminal queue outcomes even when HTTP sharing is
disabled. A removed row has an unknown outcome, never an inferred success.
Audits are append-only, fsynced before approval executes, created with mode
0600, and never contain the bearer token or downloaded file contents. Other
processes with the user's normal filesystem and D-Bus access are not sandboxed.

The GTK `agent_bridge` module renders opt-ins and decisions; newly inserted
commands focus Deny only after their first allocation. An idle callback alone
runs before GTK has usable bounds and leaves approval controls below the fold.
The shared `dialog::follow_focus` then scrolls the complete controls into view.
Primary MCP references and faro prior-art credit are in
`crates/owlery-cli/README.md`.

## Who may call what on the bus (2026-12-22)

Most of the D-Bus surface answers any process of this user, and that is deliberate: the
CLI and an agent are clients. A few methods hand out power rather than ask for it, and
`caller.rs` checks the caller's executable (`/proc/<pid>/exe`) for those:

- **The window alone** can call `Bridge1.Enable`, `Grant` and `Decide`. On
  `Secrets1` this applies to `PendingQuestions`, `ProvideSecret`, `CancelSecret`,
  `CredentialUses`, `RetrySecret`, `ForgetSecret`, `ChangeMasterPassword` and
  `RemoveVault`.
- **The window or its installation's askpass helper** can call `Secrets1.Ask`
  and `AskForJob`. The helper must run under ssh launched by the window for
  browsing or the daemon for transfers.

The window and helper register their roles on the connections that make the
calls. Flatpak checks the unique sender's registration and the bus proxy PID.
For native installations, a permission denial reading the executable across
different user namespaces can use registration with the installed executable's
device and inode and a process check. An unrelated executable still fails.

These checks limit direct calls. Programs running as the same Linux user
still share that user's privileges. Debug builds allow the end-to-end
tests to set `OWLERY_TEST_ANY_CALLER`. Release builds ignore it.

