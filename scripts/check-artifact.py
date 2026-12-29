#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Review the unpacked contents of a release artifact before it is published.

    check-artifact.py ROOT [--third-party DIR]...

ROOT is a directory holding what a user would download, unpacked. Every file
under it is read, symlinks are not followed, and the script exits non-zero if
anything should not ship:

  - the publication scanner's rules (check-publication.py): private keys,
    tokens and personal home paths;
  - the home directory of whoever is running this, anywhere at all, because
    that is how a build machine leaks into an artifact;
  - files that are generated state, never source: the rig's keys and
    certificates, Python bytecode, a Cargo target directory, Wrangler's cache.

Directories named with --third-party (relative to ROOT, such as `vendor`) hold
other people's published code. Their test keys and example paths are theirs to
ship, so there only the builder's home directory counts.

Values are never printed: a finding names the file and the rule.
"""
import argparse
import importlib.util
import os
import re
import sys
from pathlib import Path, PurePosixPath

_spec = importlib.util.spec_from_file_location(
    'scan', Path(__file__).with_name('check-publication.py'))
scan = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(scan)

# Generated state that `.gitignore` keeps out of the repository. `git archive`
# honours that, but an artifact made any other way might not.
GENERATED = [
    (re.compile(r'(^|/)spike/rig/(hostkey|id_spike|authorized_keys|known_hosts|'
                r'sshd_config|ssh_config|sshd\.|sandbox/|ftpenv/|ftpd|ftps\.)'),
     'rig-state'),
    (re.compile(r'(^|/)__pycache__/|\.pyc$'), 'bytecode'),
    (re.compile(r'(^|/)target/(debug|release)/'), 'build-output'),
    (re.compile(r'(^|/)\.wrangler/'), 'wrangler-cache'),
    (re.compile(r'(^|/)\.cloudflare/'), 'cloudflare-cache'),
    (re.compile(r'(^|/)(\.env|\.netrc|\.npmrc)$'), 'credentials-file'),
    (re.compile(r'(^|/)id_(rsa|ecdsa|ed25519|dsa)(\.pub)?$'), 'ssh-key-file'),
    (re.compile(r'(^|/)CLAUDE\.local\.md$'), 'private-notes'),
]


def builder_home():
    home = os.path.expanduser('~').rstrip('/')
    # A home of `/` or `/root` in a container is not a person's directory.
    if home in ('', '/', '/root'):
        return None
    return (home + '/').encode()


def check(root, third_party=(), home=None):
    """Return (relative path, rule) pairs for everything under root that must not ship."""
    root = Path(root)
    third_party = [PurePosixPath(p.strip('/')) for p in third_party]
    found = []
    def unreadable(error):
        raise error

    for dirpath, dirnames, filenames in os.walk(root, followlinks=False, onerror=unreadable):
        for name in sorted(dirnames + filenames):
            path = Path(dirpath) / name
            rel = PurePosixPath(path.relative_to(root).as_posix())
            ours = not any(rel == t or t in rel.parents for t in third_party)
            if ours:
                shown = rel.as_posix() + ('/' if not path.is_symlink() and path.is_dir() else '')
                for pattern, rule in GENERATED:
                    if pattern.search(shown):
                        found.append((rel.as_posix(), rule))
                        break
            if path.is_symlink():
                # Not followed, but where it points ships too, and an absolute
                # target is a path on the machine that made the artifact.
                target = os.fsencode(os.readlink(path))
                if target.startswith(b'/'):
                    found.append((rel.as_posix(), 'absolute-symlink'))
                else:
                    # Check the path in the archive without dereferencing it.
                    dest = os.path.normpath(rel.parent / os.fsdecode(target))
                    if dest == '..' or dest.startswith('../'):
                        found.append((rel.as_posix(), 'escaping-symlink'))
                if home and target.startswith(home):
                    found.append((rel.as_posix(), 'builder-home'))
                continue
            if not path.is_file():
                if not path.is_dir():
                    found.append((rel.as_posix(), 'special-file'))
                continue
            data = path.read_bytes()
            if home and home in data:
                found.append((rel.as_posix(), 'builder-home'))
            if ours:
                found.extend((rel.as_posix(), rule) for rule in scan.findings(data))
    return found


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('root')
    parser.add_argument('--third-party', action='append', default=[], metavar='DIR')
    args = parser.parse_args(argv)
    if not Path(args.root).is_dir():
        print(f'check-artifact: {args.root} is not a directory', file=sys.stderr)
        return 2
    found = check(args.root, args.third_party, builder_home())
    for rel, rule in found:
        print(f'{rel}: {rule} (value withheld)')
    files = sum(len(f) for _, _, f in os.walk(args.root))
    print(f'check-artifact: {files} files read, {len(found)} findings')
    return 1 if found else 0


if __name__ == '__main__':
    sys.exit(main())
