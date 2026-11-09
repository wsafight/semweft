import hashlib
import json
import os
from pathlib import Path
import plistlib
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
import zipfile

SCRIPTS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SCRIPTS))

import export_preview
import install
import preview


def completed(args, stdout='', stderr='', returncode=0):
    return subprocess.CompletedProcess(args, returncode, stdout, stderr)


def plist_version(value='1.2.3', build='7', short=None):
    return {
        'CFBundleShortVersionString': short or value.split('-', 1)[0].split('+', 1)[0],
        install.SEMANTIC_VERSION_KEY: value,
        'CFBundleVersion': build,
    }


class FakePackage:
    def __init__(self, entries, bad=None):
        self.entries = entries
        self.bad = bad

    def infolist(self):
        return self.entries

    def testzip(self):
        return self.bad


def entry(name, mode=stat.S_IFREG | 0o644, size=1):
    item = zipfile.ZipInfo(name)
    item.external_attr = mode << 16
    item.file_size = size
    item.compress_size = size
    return item


class SemVerTests(unittest.TestCase):
    def test_default_versions_come_from_cargo(self):
        desktop, engine = preview.package_versions()
        self.assertEqual('0.1.0-dev', desktop)
        self.assertEqual('0.1.0-dev', engine)

    def test_semver_accepts_prerelease_and_build_metadata(self):
        for value in ('0.1.0-dev', '1.2.3-rc.1+build.007', '1.0.0-1alpha',
                      '1.0.0-0.3.7', '1.0.0-x-y-z.--', '1.0.0+001'):
            with self.subTest(value=value):
                self.assertEqual(value, preview.SemVer(value).value)
                self.assertEqual(value, install.SemVer(value).value)

    def test_semver_rejects_invalid_identifiers_and_leading_zeroes(self):
        for value in ('1.0', '01.0.0', '1.0.0-', '1.0.0+', '1.0.0-alpha..1',
                      '1.0.0-01', '1.0.0-alpha_1', '1.0.0+meta_data', 'v1.0.0'):
            with self.subTest(value=value):
                with self.assertRaises(ValueError):
                    preview.SemVer(value)

    def test_semver_official_precedence_and_build_equality(self):
        values = ['1.0.0-alpha', '1.0.0-alpha.1', '1.0.0-alpha.beta', '1.0.0-beta',
                  '1.0.0-beta.2', '1.0.0-beta.11', '1.0.0-rc.1', '1.0.0']
        parsed = [install.SemVer(value) for value in values]
        self.assertEqual(parsed, sorted(parsed))
        self.assertEqual(install.SemVer('1.0.0+one'), install.SemVer('1.0.0+two'))
        self.assertFalse(install.SemVer('1.0.0+one') < install.SemVer('1.0.0+two'))

    def test_apple_short_version_is_numeric_core_only(self):
        semantic, number = install.version(plist_version('1.2.3-rc.1+build.9', '8'))
        self.assertEqual('1.2.3-rc.1+build.9', semantic.value)
        self.assertEqual(8, number)
        with self.assertRaisesRegex(ValueError, 'numeric major.minor.patch'):
            install.version(plist_version('1.2.3-rc.1', short='1.2.3-rc.1'))
        with self.assertRaisesRegex(ValueError, 'disagree'):
            install.version(plist_version('1.2.4-rc.1', short='1.2.3'))

    def test_upgrade_rejects_same_and_downgrade_but_allows_new_build(self):
        existing = plist_version('1.2.3-rc.1+old', '7')
        with self.assertRaises(ValueError):
            install.ensure_upgrade(plist_version('1.2.3-rc.1+new', '7'), existing)
        with self.assertRaises(ValueError):
            install.ensure_upgrade(plist_version('1.2.3-alpha', '8'), existing)
        install.ensure_upgrade(plist_version('1.2.3-rc.1+new', '8'), existing)
        install.ensure_upgrade(plist_version('1.2.3', '1'), existing)
        install.ensure_upgrade(plist_version('1.2.4-dev', '1'), plist_version('1.2.3', '999'))


class PreviewPolicyTests(unittest.TestCase):
    def test_source_provenance_reports_revision_dirty_and_commit_count(self):
        calls = []

        def run(args, **kwargs):
            calls.append(args)
            if 'rev-parse' in args:
                return completed(args, stdout='a' * 40 + '\n')
            if 'status' in args:
                return completed(args, stdout='?? untracked.py\n')
            return completed(args, stdout='42\n')

        with mock.patch.object(preview.subprocess, 'run', side_effect=run):
            source = preview.source_provenance(Path('/repo'))
        self.assertEqual({'revision': 'a' * 40, 'dirty': True, 'status': 'dirty', 'commit_count': 42}, source)
        self.assertIn('--untracked-files=all', calls[1])

    def test_no_commit_is_conservatively_dirty(self):
        with mock.patch.object(preview.subprocess, 'run', return_value=completed(['git'], returncode=128)):
            source = preview.source_provenance(Path('/repo'))
        self.assertIsNone(source['revision'])
        self.assertTrue(source['dirty'])
        self.assertEqual('no_commit', source['status'])

    def test_preview_build_number_is_reproducible_commit_count(self):
        source = {'revision': 'a' * 40, 'commit_count': 123, 'dirty': True}
        self.assertEqual(('123', 'git_commit_count'), preview.resolve_build_number(None, source))
        self.assertEqual(('9', 'explicit'), preview.resolve_build_number('9', source, True))
        for invalid in ('0', '01', '-1', '1.0', 'abc'):
            with self.subTest(invalid=invalid), self.assertRaises(SystemExit):
                preview.resolve_build_number(invalid, source)
        with self.assertRaisesRegex(SystemExit, 'explicit'):
            preview.resolve_build_number(None, source, True)
        with self.assertRaisesRegex(SystemExit, 'without a source commit'):
            preview.resolve_build_number(None, {'revision': None, 'commit_count': None})

    def assert_formal_rejected_before_build(self, source, number='2'):
        with mock.patch.object(preview.sys, 'platform', 'darwin'), \
                mock.patch.object(preview, 'source_provenance', return_value=source), \
                mock.patch.object(preview.subprocess, 'run') as run:
            with self.assertRaises(SystemExit):
                preview.build(release=True, sign_identity='Developer ID Application: Example',
                              app_version='1.2.3', build_number=number)
            run.assert_not_called()

    def test_formal_release_rejects_dirty_or_missing_commit(self):
        self.assert_formal_rejected_before_build({'revision': 'a' * 40, 'dirty': True, 'commit_count': 4})
        self.assert_formal_rejected_before_build({'revision': None, 'dirty': True, 'commit_count': None})

    def test_formal_release_requires_explicit_build_number(self):
        self.assert_formal_rejected_before_build(
            {'revision': 'a' * 40, 'dirty': False, 'commit_count': 4}, number=None)

    def test_source_changes_during_build_invalidate_provenance(self):
        clean = {'revision': 'a' * 40, 'dirty': False, 'status': 'clean', 'commit_count': 4}
        preview.ensure_source_stable(clean, dict(clean), True)
        with self.assertRaisesRegex(SystemExit, 'became dirty'):
            preview.ensure_source_stable(clean, {**clean, 'dirty': True, 'status': 'dirty'}, True)
        with self.assertRaisesRegex(RuntimeError, 'ambiguous provenance'):
            preview.ensure_source_stable(clean, {**clean, 'revision': 'b' * 40})
        with self.assertRaisesRegex(RuntimeError, 'ambiguous provenance'):
            preview.ensure_source_stable(clean, {**clean, 'dirty': True, 'status': 'dirty'})

    def test_lockfile_provenance_hashes_real_bytes(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'crates/semweft-desktop').mkdir(parents=True)
            (root / 'Cargo.lock').write_bytes(b'root lock\n')
            (root / 'crates/semweft-desktop/Cargo.lock').write_bytes(b'desktop lock\n')
            locks = preview.dependency_locks(root)
        self.assertEqual(hashlib.sha256(b'root lock\n').hexdigest(), locks['Cargo.lock']['sha256'])
        self.assertEqual(13, locks['crates/semweft-desktop/Cargo.lock']['size_bytes'])

    def test_publish_replaces_old_app_without_stale_resources(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            staging = root / 'staging'
            staging.mkdir()
            staged_app = staging / 'Semweft Preview.app'
            (staged_app / 'Contents/Resources').mkdir(parents=True)
            (staged_app / 'Contents/Resources/new').write_text('new')
            app = root / 'Semweft Preview.app'
            (app / 'Contents/Resources').mkdir(parents=True)
            (app / 'Contents/Resources/stale').write_text('stale')
            staged_archive = staging / 'release.zip'
            staged_archive.write_bytes(b'new archive')
            archive = root / 'release.zip'
            archive.write_bytes(b'old archive')
            staged_metadata = staging / 'release.json'
            staged_metadata.write_text('{"new": true}')
            metadata = root / 'release.json'
            metadata.write_text('{"old": true}')
            preview.publish(staging, [(staged_app, app), (staged_archive, archive), (staged_metadata, metadata)])
            self.assertFalse((app / 'Contents/Resources/stale').exists())
            self.assertEqual('new', (app / 'Contents/Resources/new').read_text())
            self.assertEqual(b'new archive', archive.read_bytes())
            self.assertEqual({'new': True}, json.loads(metadata.read_text()))

    def test_publish_failure_restores_app_archive_and_metadata(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            staging = root / 'staging'
            staging.mkdir()
            staged_app = staging / 'app'
            staged_app.mkdir()
            (staged_app / 'value').write_text('new')
            app = root / 'app'
            app.mkdir()
            (app / 'value').write_text('old')
            staged_archive = staging / 'release.zip'
            staged_archive.write_bytes(b'new')
            archive = root / 'release.zip'
            archive.write_bytes(b'old')
            staged_metadata = staging / 'release.json'
            staged_metadata.write_text('new')
            metadata = root / 'release.json'
            metadata.write_text('old')
            original = Path.replace

            def fail_archive(path, target):
                if path == staged_archive:
                    raise OSError('injected archive publication failure')
                return original(path, target)

            with mock.patch.object(Path, 'replace', new=fail_archive):
                with self.assertRaisesRegex(OSError, 'injected'):
                    preview.publish(staging, [(staged_app, app), (staged_archive, archive),
                                              (staged_metadata, metadata)])
            self.assertEqual('old', (app / 'value').read_text())
            self.assertEqual(b'old', archive.read_bytes())
            self.assertEqual('old', metadata.read_text())


class ArchiveTests(unittest.TestCase):
    def assert_unsafe(self, entries):
        with self.assertRaises(ValueError):
            install.validate_archive(FakePackage(entries))

    def test_valid_ditto_shape_and_apple_double_entries(self):
        entries = [entry('Semweft Preview.app/', stat.S_IFDIR | 0o755, 0),
                   entry('Semweft Preview.app/Contents/Info.plist'),
                   entry('__MACOSX/Semweft Preview.app/._Contents')]
        install.validate_archive(FakePackage(entries))

    def test_path_traversal_absolute_aliases_and_backslashes_are_rejected(self):
        for name in ('../escape', '/absolute', 'app/../escape', './app', 'app//file',
                     '', 'app\\..\\escape'):
            with self.subTest(name=name):
                self.assert_unsafe([entry(name, stat.S_IFDIR | 0o755 if name.endswith('/') else stat.S_IFREG | 0o644)])

    def test_symlinks_special_files_and_encryption_are_rejected(self):
        self.assert_unsafe([entry('link', stat.S_IFLNK | 0o777)])
        self.assert_unsafe([entry('fifo', stat.S_IFIFO | 0o644)])
        encrypted = entry('secret')
        encrypted.flag_bits = 1
        self.assert_unsafe([encrypted])

    def test_duplicate_case_unicode_and_file_directory_collisions_are_rejected(self):
        duplicate_sets = [
            ['app/file', 'app/file'],
            ['app/file', 'APP/FILE'],
            ['app/é', 'app/e\u0301'],
            ['app', 'app/file'],
            ['app/file', 'app'],
        ]
        for names in duplicate_sets:
            with self.subTest(names=names):
                self.assert_unsafe([entry(name) for name in names])

    def test_crc_and_declared_size_limits_are_checked(self):
        with self.assertRaisesRegex(ValueError, 'CRC'):
            install.validate_archive(FakePackage([entry('app/file')], bad='app/file'))
        with mock.patch.object(install, 'MAX_BYTES', 5):
            with self.assertRaisesRegex(ValueError, 'limits'):
                install.validate_archive(FakePackage([entry('one', size=3), entry('two', size=3)]))


class InstallerTests(unittest.TestCase):
    def make_app(self, root, version='1.2.3', build='7'):
        app = root / 'Semweft Preview.app'
        executable = app / 'Contents/MacOS/SemweftPreview'
        executable.parent.mkdir(parents=True)
        executable.write_bytes(b'executable')
        with (app / 'Contents/Info.plist').open('wb') as handle:
            plistlib.dump({'CFBundleIdentifier': 'local.semweft.preview', 'CFBundleExecutable': 'SemweftPreview',
                           **plist_version(version, build)}, handle)
        return app

    def test_verify_uses_real_plist_and_allows_ad_hoc_only_explicitly(self):
        with tempfile.TemporaryDirectory() as directory:
            app = self.make_app(Path(directory))

            def run(args, **kwargs):
                if '--display' in args:
                    return completed(args, stderr='TeamIdentifier=not set\n')
                return completed(args)

            with mock.patch.object(install.subprocess, 'run', side_effect=run) as run_mock:
                metadata = install.verify(app, None, True)
            self.assertEqual('1.2.3', metadata[install.SEMANTIC_VERSION_KEY])
            self.assertFalse(any(call.args[0][0] == 'spctl' for call in run_mock.call_args_list))
            with mock.patch.object(install.subprocess, 'run', side_effect=run):
                with self.assertRaises(ValueError):
                    install.verify(app, None, False)

    def test_ad_hoc_override_does_not_skip_gatekeeper_for_developer_id(self):
        with tempfile.TemporaryDirectory() as directory:
            app = self.make_app(Path(directory))

            def run(args, **kwargs):
                if '--display' in args:
                    return completed(args, stderr='TeamIdentifier=TEAM\n')
                return completed(args)

            with mock.patch.object(install.subprocess, 'run', side_effect=run) as run_mock:
                install.verify(app, None, True)
            self.assertTrue(any(call.args[0][0] == 'spctl' for call in run_mock.call_args_list))

    def release_metadata(self, digest='a' * 64):
        return {'archive': 'Semweft-macOS.zip', 'sha256': digest, 'size_bytes': 100,
                'app_version': '1.2.3-rc.1+build.2', 'build_number': '7'}

    def test_release_metadata_is_cross_checked_not_trusted(self):
        metadata = self.release_metadata()
        plist = plist_version('1.2.3-rc.1+build.2', '7')
        install.validate_release_metadata(metadata, plist, 'Semweft-macOS.zip', 'a' * 64, 100)
        for field, value in (('sha256', 'b' * 64), ('size_bytes', 101), ('archive', 'other.zip'),
                             ('app_version', '1.2.3'), ('build_number', '8'), ('size_bytes', True)):
            with self.subTest(field=field, value=value):
                changed = dict(metadata)
                changed[field] = value
                with self.assertRaises(ValueError):
                    install.validate_release_metadata(changed, plist, 'Semweft-macOS.zip', 'a' * 64, 100)

    def test_install_still_requires_external_digest_with_release_json(self):
        with tempfile.TemporaryDirectory() as directory, mock.patch.object(install.sys, 'platform', 'darwin'):
            root = Path(directory)
            metadata = root / 'release.json'
            metadata.write_text(json.dumps(self.release_metadata()))
            with self.assertRaisesRegex(ValueError, 'trusted'):
                install.install(None, None, root / 'Installed.app', allow_ad_hoc=True, release_json=metadata)

    def test_upgrade_activation_failure_preserves_current_and_backup(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            destination = root / 'Semweft.app'
            backup = root / 'Semweft.previous.app'
            staging = root / 'staging'
            candidate = staging / 'candidate.app'
            staging.mkdir()
            for path, value in ((destination, 'current'), (backup, 'previous'), (candidate, 'new')):
                path.mkdir()
                (path / 'value').write_text(value)
            original = Path.rename

            def fail_candidate(path, target):
                if path == candidate and Path(target) == destination:
                    raise OSError('injected activation failure')
                return original(path, target)

            with mock.patch.object(Path, 'rename', new=fail_candidate):
                with self.assertRaisesRegex(OSError, 'injected'):
                    install.activate(candidate, destination, backup, staging)
            self.assertEqual('current', (destination / 'value').read_text())
            self.assertEqual('previous', (backup / 'value').read_text())
            self.assertEqual('new', (candidate / 'value').read_text())

    def test_rollback_failures_preserve_current_and_previous(self):
        for failure_point in ('activate', 'displace'):
            with self.subTest(failure_point=failure_point), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                destination = root / 'Semweft.app'
                backup = root / 'Semweft.previous.app'
                staging = root / 'staging'
                staging.mkdir()
                for path, value in ((destination, 'current'), (backup, 'previous')):
                    path.mkdir()
                    (path / 'value').write_text(value)
                displaced = staging / 'previous.app'
                original = Path.rename

                def fail(path, target):
                    if failure_point == 'activate' and path == backup and Path(target) == destination:
                        raise OSError('injected rollback activation failure')
                    if failure_point == 'displace' and path == displaced and Path(target) == backup:
                        raise OSError('injected rollback swap failure')
                    return original(path, target)

                with mock.patch.object(Path, 'rename', new=fail):
                    with self.assertRaisesRegex(OSError, 'injected'):
                        install.activate(backup, destination, backup, staging)
                self.assertEqual('current', (destination / 'value').read_text())
                self.assertEqual('previous', (backup / 'value').read_text())


class ExportTests(unittest.TestCase):
    def test_atomic_export_replaces_json_and_cleans_temporary_files(self):
        with tempfile.TemporaryDirectory() as directory:
            destination = Path(directory) / 'data.json'
            destination.write_text('old')
            export_preview.atomic_write_text(destination, '{"new": true}\n')
            self.assertEqual({'new': True}, json.loads(destination.read_text()))
            self.assertEqual([destination], list(destination.parent.iterdir()))

    def test_atomic_export_failure_keeps_old_file_and_cleans_temporary_files(self):
        with tempfile.TemporaryDirectory() as directory:
            destination = Path(directory) / 'data.json'
            destination.write_text('old')
            with mock.patch.object(Path, 'replace', side_effect=OSError('injected replace failure')):
                with self.assertRaisesRegex(OSError, 'injected'):
                    export_preview.atomic_write_text(destination, 'new')
            self.assertEqual('old', destination.read_text())
            self.assertEqual([destination], list(destination.parent.iterdir()))


if __name__ == '__main__':
    unittest.main()
