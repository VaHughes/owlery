#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check the release preview and exercise scanner rules with synthetic credentials."""
import importlib.util
from pathlib import Path
import re
import unittest
import subprocess
import tempfile
import sys
import tomllib
from urllib.parse import urlsplit
import xml.etree.ElementTree as ET

spec = importlib.util.spec_from_file_location('scan', Path(__file__).with_name('check-publication.py'))
scan = importlib.util.module_from_spec(spec)
spec.loader.exec_module(scan)


class Rules(unittest.TestCase):
    def test_sensitive_shapes(self):
        samples = {
            'private-key': b'-----BEGIN ' + b'OPENSSH PRIVATE KEY-----',
            'github-token': b'ghp_' + b'A' * 36,
            'aws-access-id': b'AKIA' + b'A' * 16,
            'slack-token': b'xoxb-' + b'1' * 24,
            'home-path': b'/home/' + b'private-person/documents',
        }
        for rule, value in samples.items():
            with self.subTest(rule=rule):
                self.assertIn(rule, scan.findings(value))

    def test_deleted_secret_is_reported_without_disclosure(self):
        script = Path(__file__).with_name("check-publication.py").resolve()
        with tempfile.TemporaryDirectory() as directory:
            def git(*args):
                subprocess.run(["git", *args], cwd=directory, check=True, capture_output=True)
            git("init")
            git("config", "user.name", "Fixture")
            git("config", "user.email", "fixture@example.com")
            secret = "ghp_" + "Z" * 36
            path = Path(directory) / "deleted.txt"
            path.write_text(secret)
            git("add", ".")
            git("commit", "-m", "fixture")
            git("rm", "deleted.txt")
            git("commit", "-m", "remove")
            result = subprocess.run([sys.executable, str(script)], cwd=directory, capture_output=True, text=True)
            self.assertEqual(1, result.returncode)
            self.assertIn("github-token", result.stdout)
            self.assertNotIn(secret, result.stdout + result.stderr)

    def test_a_path_in_a_commit_message_is_reported(self):
        script = Path(__file__).with_name("check-publication.py").resolve()
        with tempfile.TemporaryDirectory() as directory:
            def git(*args):
                subprocess.run(["git", *args], cwd=directory, check=True, capture_output=True)
            git("init")
            git("config", "user.name", "Fixture")
            git("config", "user.email", "fixture@example.com")
            git("commit", "--allow-empty", "-m", "ran in /home/" + "private-person/project")
            result = subprocess.run([sys.executable, str(script)], cwd=directory, capture_output=True, text=True)
            self.assertEqual(1, result.returncode)
            self.assertIn("commit message", result.stdout)
            self.assertNotIn("private-person", result.stdout + result.stderr)

    def test_documentation_and_fixture_paths(self):
        for value in (b'ghp_', b'BEGIN RSA PRIVATE KEY', b'/home/u/file', b'/home/someone/file',
                      b'/home/tester/.ssh', b'/home/remote/upload', b'/home/you/.ssh'):
            self.assertEqual([], scan.findings(value))


artifact_spec = importlib.util.spec_from_file_location(
    'artifact', Path(__file__).with_name('check-artifact.py'))
artifact = importlib.util.module_from_spec(artifact_spec)
artifact_spec.loader.exec_module(artifact)


class Artifact(unittest.TestCase):
    """The release check reads unpacked artifacts; every fixture here is synthetic."""

    def tree(self, files):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        for rel, data in files.items():
            path = root / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        return root

    def test_a_clean_tree_passes(self):
        root = self.tree({'owlery-0.1.0/README.md': b'see /home/u/file', 'owlery-0.1.0/src/a.rs': b'fn main() {}'})
        self.assertEqual([], artifact.check(root, home=b'/home/' + b'builder-person/'))

    def test_builder_home_is_found_even_in_third_party_code(self):
        home = b'/home/' + b'builder-person/'
        root = self.tree({
            'owlery-0.1.0/bin/owlery': b'\0panic at ' + home + b'.cargo/registry/x.rs\0',
            'owlery-0.1.0/vendor/dep/src/lib.rs': b'// built in ' + home + b'src',
        })
        found = artifact.check(root, ['owlery-0.1.0/vendor'], home)
        self.assertIn(('owlery-0.1.0/bin/owlery', 'builder-home'), found)
        self.assertIn(('owlery-0.1.0/vendor/dep/src/lib.rs', 'builder-home'), found)

    def test_third_party_keys_and_paths_are_theirs_to_ship(self):
        root = self.tree({
            'x/vendor/rustls/tests/key.pem': b'-----BEGIN ' + b'RSA PRIVATE KEY-----',
            'x/vendor/dep/README.md': b'/home/' + b'upstream-author/notes',
        })
        self.assertEqual([], artifact.check(root, ['x/vendor'], b'/home/' + b'builder-person/'))

    def test_our_own_secrets_and_generated_state_are_refused(self):
        root = self.tree({
            'x/src/k.txt': b'-----BEGIN ' + b'OPENSSH PRIVATE KEY-----',
            'x/spike/rig/hostkey_ed25519': b'k',
            'x/scripts/__pycache__/a.cpython-314.pyc': b'',
            'x/target/release/owlery': b'',
            'x/.env': b'A=1',
        })
        rules = {rule for _, rule in artifact.check(root, home=None)}
        self.assertTrue({'private-key', 'rig-state', 'bytecode', 'build-output', 'credentials-file'} <= rules, rules)

    def test_reject_a_relative_symlink_that_leaves_the_archive(self):
        root = self.tree({'x/README.md': b'ok'})
        (root / 'x/up').symlink_to('../x/README.md')
        (root / 'x/outside').symlink_to('../../private')
        self.assertEqual([('x/outside', 'escaping-symlink')], artifact.check(root))

    def test_avoid_reading_pipes_in_unpacked_artifacts(self):
        import os
        root = self.tree({})
        os.mkfifo(root / 'pipe')
        self.assertEqual([('pipe', 'special-file')], artifact.check(root))

    def test_symlinks_are_read_not_followed(self):
        root = self.tree({'x/README.md': b'ok'})
        (root / 'x/relative').symlink_to('README.md')
        (root / 'x/absolute').symlink_to('/' + 'home/builder-person/notes')
        found = artifact.check(root, home=b'/home/' + b'builder-person/')
        self.assertIn(('x/absolute', 'absolute-symlink'), found)
        self.assertIn(('x/absolute', 'builder-home'), found)
        self.assertNotIn('x/relative', [rel for rel, _ in found])

    def test_output_withholds_values(self):
        secret = 'ghp_' + 'Q' * 36
        root = self.tree({'x/notes.txt': secret.encode()})
        script = Path(__file__).with_name('check-artifact.py')
        result = subprocess.run([sys.executable, str(script), str(root)], capture_output=True, text=True)
        self.assertEqual(1, result.returncode)
        self.assertIn('github-token', result.stdout)
        self.assertNotIn(secret, result.stdout + result.stderr)


class InstalledGuides(unittest.TestCase):
    def test_local_links_and_sections_open_offline(self):
        root = Path(__file__).resolve().parents[1]
        with tempfile.TemporaryDirectory() as directory:
            share = Path(directory) / 'share'
            subprocess.run(['bash', 'packaging/install-docs.sh', str(share)], check=True, cwd=root)
            docs = share / 'doc/owlery'
            for guide in ['README.md', 'BETA.md', 'CLI.md', 'SECURITY.md', 'protocol-notes.md']:
                text = (docs / guide).read_text()
                self.assertNotIn('<!-- source-only', text)
                self.assertNotIn('<!-- /source-only', text)
                self.assertGreater(len(text), 200)
                for link in re.findall(r'\]\(([^)\s]+)\)', text):
                    url = urlsplit(link)
                    if url.scheme:
                        continue
                    with self.subTest(guide=guide, link=link):
                        target = (docs / (url.path or guide)).resolve()
                        self.assertTrue(target.is_relative_to(share.resolve()))
                        self.assertTrue(target.is_file())
                        if url.fragment:
                            headings = re.findall(r'^#+ (.+)$', target.read_text(), re.MULTILINE)
                            self.assertIn(url.fragment, [h.lower().replace(' ', '-') for h in headings])
            self.assertIn('GPL-3.0-or-later', (docs / 'README.md').read_text())


class LaunchSite(unittest.TestCase):
    def setUp(self):
        self.script = Path(__file__).resolve().with_name('stage-site.py')
        self.root = self.script.parents[1]
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.out = Path(directory.name) / 'launch'

    def stage(self, *args):
        return subprocess.run([sys.executable, '-B', str(self.script), str(self.out), *args],
                              capture_output=True, text=True)

    def test_release_fingerprint_is_complete_and_shown_on_the_home_page(self):
        self.assertNotEqual(0, self.stage('--fingerprint', 'deadbeef').returncode)
        self.assertFalse(self.out.exists())
        result = self.stage('--fingerprint', '01ab' * 10)
        self.assertEqual(0, result.returncode, result.stderr)
        home = (self.out / 'index.html').read_text()
        self.assertEqual(home.count('id="release-key"'), 1)
        self.assertIn(' '.join(['01AB'] * 10), home)

    def test_release_links_and_local_assets(self):
        result = self.stage()
        self.assertEqual(0, result.returncode, result.stderr)
        with (self.root / 'Cargo.toml').open('rb') as stream:
            package = tomllib.load(stream)['workspace']['package']
        version, repo = package['version'], package['repository']
        sitemap = ET.parse(self.out / 'sitemap.xml')
        pages = {urlsplit(loc.text).path.lstrip('/') + 'index.html'
                 for loc in sitemap.findall('.//{*}loc')}
        pages.add('404.html')
        self.assertEqual(pages, {str(p.relative_to(self.out)) for p in self.out.rglob('*.html')})
        self.assertFalse((self.out / 'README.md').exists())
        self.assertTrue((self.out / 'fonts/OFL.txt').is_file())
        for page in sorted(pages):
            with self.subTest(page=page):
                html = (self.out / page).read_text()
                self.assertIn(f'{repo}/releases/tag/v{version}', html)
                self.assertIn(f'{repo}/blob/v{version}/BETA.md', html)
                self.assertNotIn('not released', html.lower())
                self.assertIn('Not released yet', (self.root / 'site' / page).read_text())
                for url in re.findall(r'(?:href|src|srcset)="(/[^"]*)"', html):
                    target = self.out / urlsplit(url).path.lstrip('/')
                    if target.is_dir():
                        target = target / 'index.html'
                    self.assertTrue(target.is_file(), url)
                self.assertNotRegex(html, r'(?:src|srcset)="(?:https?:)?//')

    def test_existing_output_survives(self):
        self.out.mkdir()
        proof = self.out / 'index.html'
        proof.write_text('existing site')
        self.assertNotEqual(0, self.stage().returncode)
        self.assertEqual('existing site', proof.read_text())

    def test_missing_release_marker_fails_closed(self):
        spec = importlib.util.spec_from_file_location('stage', self.script)
        stage = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(stage)
        with self.assertRaisesRegex(ValueError, 'expected one release marker'):
            stage.stage_page('<p>Old copy</p>', Path('index.html'), '0.1.0', 'https://example.org')


if __name__ == '__main__':
    unittest.main()
