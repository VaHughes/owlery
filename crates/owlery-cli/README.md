# Owlery command line and Agent Bridge

`owlery-cli` talks to the running Owlery daemon on the session D-Bus. It reads
exactly the same saved profiles as the window. `owlery-cli profiles` prints their
names and roots. A name containing spaces needs shell quotes.

```sh
owlery-cli ls 'Production' logs
owlery-cli cp 'Production' build.tar.gz releases/build.tar.gz --yes
owlery-cli cp 'Production' downloaded.log logs/service.log --download --yes
owlery-cli mv 'Production' downloaded.log logs/service.log --download --yes
owlery-cli rm 'Production' releases/old.tar.gz --yes
owlery-cli sync 'Production' --dry-run --mirror --exclude '.git'
owlery-cli remote-copy 'Staging' 'Production' public/assets --yes
```

Remote paths are relative to the saved remote folder. Relative local paths start
at the saved local folder; absolute local paths must remain within that folder.
Path traversal, symlinks and incomplete tree walks are refused. Copy and move
operate on one file. Sync produces the shared additive or mirror plan, including
held files, and never executes it. Use the GUI's interactive sync or Automations
to execute a tree sync. The complete-walk cap is 20,000 entries.

`--dry-run`, `--mirror` and `--exclude` belong only to `sync`; other commands reject
them rather than ignoring them. `remote-copy` accepts `--yes` and `--replace` and
rejects unknown options. Use `--` before positional filenames beginning with `-`;
arguments after it are filenames, not approval flags.

Mutations show the exact operation and require typing `yes`, or explicit `--yes`
for scripts. An existing transfer destination additionally requires `--replace`.
Ordinary transfers wait for queue completion; `--detach` leaves them running.
Ctrl+C while waiting requests cancellation. The CLI reports which jobs it
could not cancel. An operation already in its final step can still finish,
including removal of the original in a move. Check Transfers and History
before trying again. Remote-copy starts a durable coordinator plan and
returns its ID. Follow its progress in Owlery.

Replacements and deletion reviews use SHA-256, with a 64 MiB check ceiling and the
current snapshot retention ceiling. Deletion is refused if the reviewed version
cannot be kept. Guarded file transfers and deletions recheck before committing;
a changed destination is refused. The final SFTP check and delete/replace RPC
cannot be atomic because SFTP has no content-based compare-and-swap operation.
The daemon keeps snapshots and records the operation journal. Authentication
questions may require the GUI. Plaintext FTP/WebDAV profiles are refused here;
use an encrypted saved profile. A protocol must also support the guarded commit
needed by an operation: FTP/FTPS cannot atomically create a remote destination
without replacement, so such guarded uploads fail closed. Listing and other
supported operations remain available.

## Agent Bridge

Open **Agent access and approvals** in Owlery (Ctrl+Shift+A in a connected
browser). Enable the bridge, then explicitly share a saved SFTP profile. Copy the
endpoint, bearer token, and displayed session ID into the MCP client's local
configuration. The token is displayed only when enabling; disabling and enabling
again rotates it. Do not put it in a command line, a checked-in configuration or
logs. Opening the manager alone grants no access.

The endpoint binds only to `127.0.0.1` on an ephemeral port. Browser Origin and
Host headers are validated, HTTP requests require the bearer token, and MCP
session IDs are issued at initialization. The server implements
[MCP Streamable HTTP 2025-06-18](https://modelcontextprotocol.io/specification/2025-06-18/basic/transports)
with JSON responses; optional standalone SSE/GET returns 405. A native client
must send `Accept: application/json, text/event-stream` and the negotiated
`MCP-Protocol-Version` and `Mcp-Session-Id` headers after initialization.

There is one [MCP tool](https://modelcontextprotocol.io/specification/2025-06-18/server/tools),
`owlery_command`, with arguments `session` and `command`:

```json
{
  "session": "the session ID displayed by Owlery",
  "command": { "op": "list", "profile": "Staging", "path": "logs" }
}
```

Commands are `list`, `copy`, `move`, `delete`, and `sync`. Copy/move add `local`,
`remote`, and `direction` (`upload`/`download`); delete uses `path`; sync adds
`direction` and optional `excludes` and `mirror`, and is always a dry run.
Every invocation—including reads—waits for an explicit Approve or Deny in the
manager. Replacements need a second opt-in checkbox. A command approval is
single-use; reused MCP request IDs are rejected. Pending approvals expire after
three minutes. Each run is limited to 32 shared sessions, 32 MCP clients, and
32 outstanding approvals; reconnecting the bridge resets them.

Stop sharing revokes the session and pending requests. Disable revokes all
sessions and the bearer token. Daemon restart starts disabled. Already approved
transfers continue in the normal persistent queue. The returned job IDs mean
queued work, not completed transfers. The Agent review screen resolves those
jobs against the operation history.

The append-only `agent-audit.jsonl` in Owlery's state directory records requests,
decisions, errors, queue IDs and eventual queue outcomes. A daemon-owned watcher
recovers unfinished audit records on restart. A job removed before its outcome
was observed is recorded as unknown, never as successful. It is created with mode 0600. Approval cannot
execute if its audit entry cannot be durably written. Tokens and file contents
are excluded from this log. This is a trusted local desktop management surface;
it does not sandbox other processes running under your user account.

The session opt-in and per-command review design credits faro's Agent Bridge as
prior art. No code is copied from it.

## Validation

`cargo test -p owlery-cli` exercises argument policy. Daemon command and bridge
tests cover approval/replay/authentication boundaries and live SFTP operations.
`./scripts/test-cli.sh` runs the real CLI and daemon on a private session bus;
it needs the local SFTP rig and freshly built binaries. `./scripts/uitest/bridge.sh`
uses the real GTK controls and a real MCP HTTP client and needs an idle desktop.
