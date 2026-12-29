#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Run from the source tree with the installation's share directory.
set -euo pipefail
share=${1:?pass the target share directory}
docs="$share/doc/owlery"
install -Dm644 LICENSE "$share/licenses/owlery/LICENSE"
install -Dm644 protocol-notes.md "$docs/protocol-notes.md"
install -Dm644 site/screenshots/transfer.png "$docs/transfer.png"
install -Dm644 crates/owlery-cli/README.md "$docs/CLI.md"
for page in README.md BETA.md SECURITY.md; do
  install -Dm644 "$page" "$docs/$page"
  # Keep the tester instructions usable without a checkout or network.
  sed -i \
    -e '/^<!-- source-only -->$/,/^<!-- \/source-only -->$/d' \
    -e 's|(crates/owlery-cli/README.md)|(CLI.md)|g' \
    -e 's|(site/screenshots/transfer.png)|(transfer.png)|g' \
    -e 's|(LICENSE)|(../../licenses/owlery/LICENSE)|g' \
    "$docs/$page"
done
