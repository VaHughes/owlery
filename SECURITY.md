# Security

Report suspected vulnerabilities privately to **hello@owlery.io**. Include the affected
version, protocol and a minimal reproduction using disposable files and credentials.
Do not attach real passwords, private keys, vaults, saved sessions or unredacted logs.
The 0.1.0 beta is for testing with replaceable files. Fixes land on main.
There is no supported stable release yet.

Owlery uses the system SSH client for SFTP and validates HTTP TLS certificates. Plain
FTP and explicitly selected plaintext HTTP cannot protect credentials in transit.
The daemon is the credential authority. Saving passwords is opt-in. The optional
Agent Bridge binds to loopback and requires explicit sharing and command approval.

**Use a trusted desktop session.** The daemon checks who calls its credential
and approval methods. Native builds normally check the executable and, for
the password helper, its SSH parents. Flatpak proxies and some isolated user
services prevent direct executable checks. In those cases Owlery checks the
sending connection's registered role and process against the window or service.
Native registrations also include the installed file's device and inode.
These identifiers are public. The checks reject ordinary unrelated callers
but cannot authenticate a hostile process running as your Linux user. Avoid
giving untrusted programs shell access to a session with saved credentials.

<!-- source-only -->
Before publishing a branch or release, run `python3 scripts/check-publication.py`. It
scans reachable Git blobs, commit messages and tracked files for selected credential
formats and personal home paths, reporting object IDs and rule names without the matching
values. `python3 scripts/test-publication.py` checks the detection rules.

This is a heuristic check, not a security certification. It does not detect arbitrary
passwords or inspect ignored files. Review commit identities, screenshots, build
artifacts and release archives separately. Run `cargo audit` and the live protocol
tests before a release.
<!-- /source-only -->
