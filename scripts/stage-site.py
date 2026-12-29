#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Prepare a local copy of owlery.io for review when the first beta is public.

The normal site keeps its pre-release notices. This command needs a new
output directory and never deploys, changes site/ or contacts GitHub.
"""
import argparse
import re
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SITE = ROOT / 'site'


def once(html, pattern, replacement, page):
    result, count = re.subn(pattern, replacement, html, flags=re.DOTALL)
    if count != 1:
        raise ValueError(f'{page}: expected one release marker, found {count}')
    return result


def stage_page(html, page, version, repo, fingerprint=None):
    release = f'{repo}/releases/tag/v{version}'
    guide = f'{repo}/blob/v{version}/BETA.md'
    html = once(html, r'</span>Not released yet</span>',
                f'</span>{version} beta</span>', page)
    html = html.replace(' Not released yet.', f' Linux beta {version}.')
    html = once(html, r'<p>Owlery is built and works, and is not released yet\..*?</p>',
                f'<p><a href="{repo}">Source on GitHub</a> · '
                f'<a href="{release}">Linux downloads</a> · '
                '<a href="mailto:hello@owlery.io?subject=Owlery">hello@owlery.io</a></p>', page)
    status = f'''<div class="status" role="note" aria-label="Release status">
    <p><strong>Owlery {version} for Linux is a public beta.</strong>
    Try it with copies of your files. Choose the x86-64 Arch package,
    the Flatpak bundle or the source archive.</p>
    <p class="release-links">
      <a class="download" href="{release}">Download the beta</a>
      <a href="{guide}">Verify, install and try a transfer</a>
    </p>
  </div>'''
    if page == Path('404.html'):
        html = once(html, r'<p class="lede">Nothing on owlery\.io.*?</p>',
                    '<p class="lede">This address does not match a page on owlery.io.</p>\n  '
                    + status, page)
    else:
        html = once(html, r'<div class="status"[^>]*>.*?</div>', status, page)
    if page == Path('index.html'):
        if fingerprint:
            groups = ' '.join(fingerprint[i:i + 4] for i in range(0, len(fingerprint), 4))
            html = once(html, r'(<p class="release-links">.*?</p>)',
                        r'\1' + '\n    <p id="release-key">Release signing key<br>'
                        f'<code>{groups}</code></p>', page)
        html = once(html, r'<p class="small">Written down here.*?</p>',
                    f'<p><a href="{repo}">Read the source on GitHub</a></p>', page)
    if re.search(r'not released|still private|no public download|when it is out|'
                 r'no screenshots|has not had its first release', html, re.I):
        raise ValueError(f'{page}: unreleased copy remains')
    return html


def build(out, fingerprint=None):
    if fingerprint is not None:
        if not re.fullmatch(r'[a-fA-F0-9]{40}(?:[a-fA-F0-9]{24})?', fingerprint):
            raise ValueError('use the full primary key fingerprint without spaces')
        fingerprint = fingerprint.upper()
    if out.exists() or out.is_symlink() or SITE in out.resolve().parents:
        raise ValueError('choose a new directory outside site/')
    with (ROOT / 'Cargo.toml').open('rb') as stream:
        package = tomllib.load(stream)['workspace']['package']
    version, repo = package['version'], package['repository']
    if not re.fullmatch(r'\d+\.\d+\.\d+', version) or not re.fullmatch(
            r'https://github\.com/[\w.-]+/[\w.-]+', repo):
        raise ValueError('unexpected release version or repository URL')
    out.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=out.parent) as tmp:
        public = Path(tmp) / 'public'
        for source in SITE.rglob('*'):
            if source.is_symlink():
                raise ValueError(f'{source}: refusing a symlink')
            if not source.is_file():
                continue
            rel = source.relative_to(SITE)
            dest = public / rel
            dest.parent.mkdir(parents=True, exist_ok=True)
            if source.suffix == '.html':
                dest.write_text(stage_page(source.read_text(), rel, version, repo, fingerprint))
            elif (rel.as_posix() in ('style.css', 'sitemap.xml', 'robots.txt', 'fonts/OFL.txt')
                  or (rel.parent == Path('fonts') and rel.suffix == '.woff2')
                  or (rel.parent == Path('screenshots') and rel.suffix == '.png')):
                dest.write_bytes(source.read_bytes())
        public.rename(out)
    print(f'Local preview for version {version} in {out}')
    if not fingerprint:
        print('Review only. Supply --fingerprint for a release with a verified signing key.')
    print('Release links require a public repository and tag. Nothing was deployed.')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('out', type=Path)
    parser.add_argument('--fingerprint', help='full primary fingerprint from the signed release')
    try:
        args = parser.parse_args()
        build(args.out, args.fingerprint)
    except (ValueError, OSError) as error:
        parser.error(str(error))
