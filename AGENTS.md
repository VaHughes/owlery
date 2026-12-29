# Owlery

A native SFTP client for Linux, with FTP/FTPS, S3 and WebDAV. GPL-3.0-or-later. Rust and
plain GTK4 (no libadwaita). A Cargo workspace of seven crates, split into a transfer daemon
(`owlery-daemon`, D-Bus, owns every byte moved) and a window (`owlery`) that only asks and
watches.

- `CONTRIBUTING.md` — the promises a change must not break, and setup
- `docs/ARCHITECTURE.md` — layout, D-Bus surface, decisions and the seventeen invariants
- `docs/DEVELOPMENT.md` — build, run, test, package, conventions and gotchas
- `protocol-notes.md` — S3 and WebDAV behavior and limits
- `scripts/uitest/README.md` — the on-screen tests

Run `./scripts/gate.sh` before committing. Start the test servers first with
`./spike/rig/setup.sh`, or about thirty tests skip themselves. Never put personal paths,
hostnames or credentials in a tracked file or commit message.
