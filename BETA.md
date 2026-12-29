# Owlery 0.1.0 · Linux beta

Start with a test account and files you can replace. The most useful first
test is a round trip to an SFTP server you already use. Try closing the window
during a copy, reopening it and checking the queue. Please keep backups and
review the direction of any move, delete or mirror before confirming.

## Choose a build

| Build | What you need | Where the files go |
| --- | --- | --- |
| Arch package for x86-64 | A current Arch desktop with a systemd user session | Programs under `/usr/bin`, preferences in `~/.config/owlery`, queue and history in `~/.local/state/owlery` |
| Flatpak bundle for x86-64 | Flatpak, a session bus and the GNOME 51 runtime | App state under `~/.var/app/io.owlery.Owlery` |
| Source archive | Linux, GTK 4.12+, Rust 1.92+, OpenSSH and build tools | See [Build and run from source](README.md#build-and-run-from-source) |

Use one installation at a time. They share the same desktop bus names.
Finish active jobs and close the window before changing builds. For a native
install, stop the old service with `systemctl --user stop owlery-daemon`.
For Flatpak, run `flatpak kill io.owlery.Owlery` after all jobs have
finished. For a daemon you started from a terminal, press Ctrl+C there.
In `owlery-cli`, Ctrl+C requests cancellation. If the final request has
begun, the operation can still finish. Check Transfers and History.

**Check the files first.** For a public release, download your package,
`owlery-release.asc`, `SHA256SUMS` and `SHA256SUMS.asc` from the same
release into a new folder. In that folder, inspect the public key with
[GnuPG](https://www.gnupg.org/documentation/manuals/gnupg/Operational-GPG-Commands.html).

```bash
gpg --show-keys --with-fingerprint owlery-release.asc
```

Compare the full primary fingerprint with the one on
[owlery.io](https://owlery.io/#release-key). Stop if the fingerprint is
missing, differs or more than one primary key appears. Once it matches,
import the key and verify the signature and the downloaded file.

```bash
gpg --import owlery-release.asc &&
  gpg --verify SHA256SUMS.asc SHA256SUMS &&
  sha256sum --check --ignore-missing SHA256SUMS
```

Continue only if the signature is good, its primary key matches the
published fingerprint and your exact package filename shows `OK`.

Local builds marked `PREVIEW.txt` are unsigned. Use them only if you built
them yourself or trust the local checkout. Checksums alone detect changes
without establishing who built a package.

### Arch Linux

Run this from the folder containing the verified package. Launch **Owlery** from the applications menu or run `owlery`.
The first request starts the transfer service.

```bash
sudo pacman -U "$PWD/owlery-0.1.0-1-x86_64.pkg.tar.zst"
```

### Flatpak

The bundle has broad access to host files, the network, the SSH agent and
the desktop Secret Service. This lets it transfer files from mounted drives
and update `~/.ssh/known_hosts`. It uses the runtime's OpenSSH. A host-only
`ProxyCommand`, `Match exec` program or system SSH configuration may be
unavailable. Choose a native build if you rely on them.

If GNOME 51 is missing, install it from your configured Flathub remote with
`flatpak install --user flathub org.gnome.Platform//51`. Install the local
bundle and start the app.

```bash
flatpak install --user --bundle ./io.owlery.Owlery.flatpak
flatpak run io.owlery.Owlery
```

### Source

Extract either source archive, enter `owlery-0.1.0` and follow the
[build instructions](README.md#build-and-run-from-source). The
`owlery-0.1.0-vendored.tar.gz` archive includes all locked Rust dependencies
for an offline build. Use `cargo build --workspace --frozen --offline` there.
Keep `owlery`, `owlery-daemon`, `owlery-askpass` and `owlery-cli` together.

## Try a round trip

1. Follow [Your first transfer](README.md#your-first-transfer). Check the
   server fingerprint independently before trusting a new key. The SSH
   probe can disclose your username to the server. It does not send a
   password or authenticate with your private key.
2. Upload a small file with **F5**. On the local side, open a different,
   empty folder. Select the uploaded file on the server and press **F5**
   to bring it back. Compare the two files with `cmp` or your usual tool.
3. Transfer the file again to the same destination. Choose **Keep both**
   and check that both copies are present. If you previously saved a conflict
   choice, set that direction back to asking in Settings before you retry.
   Press **Ctrl+H** to inspect History.
4. If a transfer needs attention, open the queue and check the reason. Once
   you have fixed the problem, use **Retry** when offered. If you see
   **Review required**, refresh both folders. The server may have finished
   the change before the reply was lost. To recover a retained copy, move
   any file at that name aside, open History and select **Undo**. Check both
   folders before repeating a partial batch.

## Other server addresses

Enter the address in the same connection window. Supply passwords and secret
keys only in the separate credential prompt.

| Service | Example address |
| --- | --- |
| SFTP | `alex@studio.example.org` or an alias in `~/.ssh/config` |
| Explicit FTPS | `ftps://alex@files.example.org:21` |
| WebDAV over HTTPS | `webdavs://alex@files.example.org/dav/` |
| S3 over HTTPS | `s3://ACCESS_ID@storage.example.org/photos?region=us-east-1` |

For SFTP on a different port, set `Port` on the SSH alias. For WebDAV, give
the final directory URL. Redirects are refused. For S3, use one bucket and
the provider's region. Session tokens are unsupported. Before writing, Owlery
can create and delete a small probe object to check conditional writes.
It needs read, write and delete permission. If the server ignores the checks,
you can still browse and download. Large files can cost additional relay traffic.

## Limits to know

- SFTP uploads need the server's `hardlink@openssh.com` extension to add
  a file safely and `posix-rename@openssh.com` to replace one. Browsing
  and downloading can still work if either extension is unavailable.
- **Pause** keeps an unfinished transfer for later. **Cancel** removes
  the job and gives up its resume point. Owlery can retry cleanup the next
  time it transfers on that server. A final request already sent cannot
  be recalled. Wait for the result and check the destination.
- After a pause or restart, Owlery can read the server file again to
  compare the resumed transfer before putting it in place. Allow for
  the extra traffic. A quick automatic reconnect while downloading a new
  file can rely on the server's file information and an unchanged local
  partial. On SFTP and FTP, another writer can change bytes without
  changing the reported size or timestamp. If the source may have
  changed, compare both copies or start a fresh transfer.
- History retains previous versions within your configured limits. Some files
  may have no restorable copy. A remembered **Replace** choice can apply
  automatically to later copies in the same direction.
- When an upload replaces a file with a retained version, Owlery can read the
  server file twice to keep and verify that version. Above the retention
  limit or with retention disabled, Owlery checks the file information the
  server provides. A same-size edit can go undetected on SFTP and FTP.
  Choose **Keep both** if someone else may be writing to that folder.
- Moving a file in either direction reads the server copy again to compare
  the bytes before removing the original. Allow for the extra traffic.
  Owlery compares the bytes as they arrive. A failed check or removal can
  leave both copies. If the original changes while paused, a move can
  stop. Check both folders and start a new move for the version you want.
- Use private folders and avoid simultaneous writers. S3 and WebDAV
  requests rely on the server enforcing version checks. On SFTP and FTP,
  the final check and the rename or removal are separate operations. A
  server can require a new filename if it refuses a safe replacement.
  Plain FTP and plain HTTP expose credentials and data. Prefer SFTP,
  explicit FTPS or HTTPS.
- FTPS servers that require TLS session reuse can reject directory listings
  and transfers after login. Use SFTP or an FTPS client with session reuse.
  Implicit FTPS is unsupported.
- Folder operations can refuse links, special files and names that cannot be
  represented safely. A server may lack a conditional write or resume feature.
  Some transfers restart from the beginning.
- Passwords can stay in the running daemon after the window closes. Saving
  between sessions requires opting in. A desktop keyring or the optional
  encrypted vault is needed to remember secrets. If a save fails, the current
  connection can still work. Expect to be asked again after a restart.
- Agent sharing is off initially. Each shared command requires approval.
  Other programs running as your Linux user can still access that user's
  files and desktop session. The [CLI and agent guide](crates/owlery-cli/README.md)
  is also installed as `CLI.md` beside this file in the packages.
- Native SMB is outside this beta. Mounted shares appear in the local pane.
  Downloads need a private temporary folder with stable ownership and file
  identities. Adding a new file can require hard links. Some mounts, including
  FAT and exFAT drives, may refuse these operations. Try a Linux home folder.
- Hardware security keys and every combination of server and desktop have
  not been tested.

## Remove it

Finish or cancel queued jobs first. On Arch, close the window, stop the
service with `systemctl --user stop owlery-daemon` and run `sudo pacman -R owlery`.
For Flatpak, close the app, then run `flatpak kill io.owlery.Owlery` if the
service is still active and `flatpak uninstall --user io.owlery.Owlery`.
Settings, history, keyring entries and SSH configuration may remain. Review
them before removing anything, especially if you edited files remotely.

## Report a problem

Open an issue on the project's GitHub page. To keep a report private, write
to [hello@owlery.io](mailto:hello@owlery.io?subject=Owlery%200.1.0%20beta) instead.
Run `owlery --version` or `flatpak run io.owlery.Owlery --version` to identify the build.
Include the build, distribution, desktop, protocol, steps, expected result
and actual result. If a transfer failed, say which side had the original and
which files or partial files remained. Reproduce with disposable data.
Redact usernames, hostnames, paths, account IDs and tokens. Keep passwords,
keys, vaults and raw logs private. Follow the [security policy](SECURITY.md)
for a suspected vulnerability.
