#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# CI's build job, runnable locally. Not quite "if this passes, CI passes": CI
# also checks the 1.92 floor and the advisory database (ci.yml), runs on
# Ubuntu's GTK rather than this machine's, and has no rig.
set -euo pipefail
cd "$(dirname "$0")/.."

# The daemon tests no longer care whether something owns `io.owlery.Daemon`:
# each test daemon runs on a private bus of its own (`owlery_testkit::bus`).
# This script used to refuse while the name was taken, because the tests then
# talked to whoever held it. On a machine with Owlery installed that was the
# user's own service, and a plain `cargo test`, which never ran this guard,
# left test automations in a developer's real state for months.
# `scripts/uitest/preflight.sh` keeps its own check: the uitests drive the real
# app on the real bus, on purpose.

echo "── publication"; python3 scripts/test-publication.py
echo "── fmt";      cargo fmt --all -- --check
echo "── clippy";   cargo clippy --locked --workspace --all-targets -- -D warnings
echo "── tests";    cargo test --locked --workspace
echo "── palette";  ./scripts/check-no-literal-hex.sh
echo

# The rig-dependent tests skip themselves when it is down, so that a clean clone
# and CI are green — a red build nobody can fix from CI trains people to ignore
# red. The cost of that trade is that "all green" can mean "everything passed"
# or "the half that needs a server did not run", and the two look identical.
#
# So say which. Not a failure: the skip is deliberate and CI has no rig. But a
# note, because this is not hypothetical — a round of work was reported as
# proven against the live rig on the strength of a suite that had skipped every
# test in 0.00s.
if (exec 3<>/dev/tcp/127.0.0.1/2222) 2>/dev/null; then
  echo "gate: all green (rig up — the integration tests really ran)"
else
  echo "gate: all green — BUT the rig is down, so every test that needs a"
  echo "      server skipped itself. That is roughly 30 of them, including"
  echo "      every transfer, delete, rename and undo end to end."
  echo "      Start it with ./spike/rig/setup.sh and run this again before"
  echo "      believing anything about the transport or the daemon."
fi
