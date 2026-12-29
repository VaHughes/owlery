#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Scan reachable Git history and tracked working files without printing secret values.

Heuristic triage, not a guarantee: review findings privately before publication.
Commit identities are counted separately; never rewrite history automatically.
"""
import re
import subprocess
import sys
from pathlib import Path

RULES = {
    'private-key': rb'-----BEGIN (?:OPENSSH|RSA|EC|DSA|PGP|ENCRYPTED) PRIVATE KEY-----',
    'github-token': rb'\b(?:gh[pousr]_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{60,})\b',
    'aws-access-id': rb'\b(?:AKIA|ASIA)[A-Z0-9]{16}\b',
    'slack-token': rb'\bxox[baprs]-[A-Za-z0-9-]{20,}',
    'home-path': rb'/home/(?!u(?:/|\b)|b(?:/|\b)|someone\b|me\b|one\b|two\b|a(?:/|\b)|user\b|test\b|runner\b|tester\b|remote\b|you\b)[A-Za-z0-9_.-]+/',
}


def git(*args):
    return subprocess.check_output(['git', *args])


def findings(data):
    return [name for name, pattern in RULES.items() if re.search(pattern, data)]


def main():
    root = Path(git('rev-parse', '--show-toplevel').decode().strip())
    import os
    os.chdir(root)
    count = 0
    # Read every reachable blob, including deleted files and branches other than HEAD.
    objects = git('rev-list', '--objects', '--all').splitlines()
    ids = [line.split(b' ', 1)[0] for line in objects]
    types = subprocess.check_output(
        ['git', 'cat-file', '--batch-check=%(objectname) %(objecttype)'],
        input=b'\n'.join(ids) + b'\n').splitlines()
    blobs = [line.split()[0] for line in types if line.endswith(b' blob')]
    for oid in blobs:
        for rule in findings(git('cat-file', 'blob', oid.decode())):
            print(f'history {oid.decode()} {rule} (value withheld)')
            count += 1
    # A commit message is as public as a file, and a rewrite of files misses it.
    commits = [line.split()[0] for line in types if line.endswith(b' commit')]
    for oid in commits:
        for rule in findings(git('log', '-1', '--format=%B', oid.decode())):
            print(f'commit message {oid.decode()} {rule} (value withheld)')
            count += 1
    for raw in git('ls-files', '-z').split(b'\0'):
        if not raw:
            continue
        path = Path(os.fsdecode(raw))
        if path.is_symlink() or not path.is_file():
            continue
        for rule in findings(path.read_bytes()):
            # Paths can themselves contain private data. Report an opaque index.
            print(f'working-file {git("hash-object", "--", str(path)).decode().strip()} {rule} (path/value withheld)')
            count += 1
    identities = set(git('log', '--all', '--format=%ae%n%ce').splitlines())
    print(f'Scanned {len(blobs)} historical blobs and {len(commits)} commit messages; {count} findings; '
          f'{len(identities)} distinct commit emails require private review.')
    print('Limits: heuristic patterns; no remote unreachable objects, ignored files, or arbitrary passwords detected.')
    return bool(count)


if __name__ == '__main__':
    sys.exit(main())
