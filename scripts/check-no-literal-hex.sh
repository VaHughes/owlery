#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# The one invariant the theme architecture rests on:
# no literal hex colour outside the palette module.
#
# Lose this and adding "match the desktop theme" later stops being a small feature
# and becomes a refactor across every widget. It is cheap to hold from commit one,
# which is the only reason it is enforced this early.
set -uo pipefail
cd "$(dirname "$0")/.."

ALLOWED="crates/owlery-theme/src/palette.rs"

# Both .rs and .css: the window's stylesheet is where hardcoded colour would be
# most natural to write and least visible in review, so leaving CSS unchecked
# would have left the invariant guarding the wrong half of the codebase.
hits=$(grep -rnE '#[0-9a-fA-F]{3,8}\b' --include='*.rs' --include='*.css' crates/ \
       | grep -v "^${ALLOWED}:" \
       | grep -vE '^\s*//|^[^:]*:[0-9]+:\s*//' \
       || true)

if [ -n "$hits" ]; then
  echo "Literal hex colours found outside ${ALLOWED}:" >&2
  echo "$hits" >&2
  echo >&2
  echo "Colour must reach widgets as a token. See docs/ARCHITECTURE.md." >&2
  exit 1
fi
echo "ok: no literal hex outside ${ALLOWED}"
