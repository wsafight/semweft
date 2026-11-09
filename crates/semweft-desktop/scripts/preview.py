#!/usr/bin/env python3
"""Build a self-contained native GPUI macOS app."""
import argparse
import functools
import hashlib
import json
import os
from pathlib import Path
import plistlib
import platform
import re
import shutil
import subprocess
import sys
import tempfile
try:
    import tomllib
except ModuleNotFoundError:  # Xcode Command Line Tools may provide Python 3.9.
    tomllib = None

ROOT = Path(__file__).resolve().parents[3]
BUILD = ROOT / 'target/desktop-preview'
APP = BUILD / 'Semweft Preview.app'
MANIFEST = ROOT / 'crates/semweft-desktop/Cargo.toml'
SEMANTIC_VERSION_KEY = 'CFBundleSemweftVersion'
SEMVER = re.compile(
    r'^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)'
    r'(?:-((?:0|[1-9][0-9]*|[0-9A-Za-z-]*[A-Za-z-][0-9A-Za-z-]*)'
    r'(?:\.(?:0|[1-9][0-9]*|[0-9A-Za-z-]*[A-Za-z-][0-9A-Za-z-]*))*))?'
    r'(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$')


@functools.total_ordering
class SemVer:
    """A SemVer 2.0 version; build metadata does not affect precedence."""

    def __init__(self, value):
        if not isinstance(value, str) or not (match := SEMVER.fullmatch(value)):
            raise ValueError(f'Invalid SemVer 2.0 version: {value!r}')
        self.value = value
        self.core = tuple(int(match.group(index)) for index in (1, 2, 3))
        self.prerelease = tuple(match.group(4).split('.')) if match.group(4) else ()
        self.build = tuple(match.group(5).split('.')) if match.group(5) else ()

    def __eq__(self, other):
        return isinstance(other, SemVer) and self.core == other.core and self.prerelease == other.prerelease

    def __lt__(self, other):
        if not isinstance(other, SemVer):
            return NotImplemented
        if self.core != other.core:
            return self.core < other.core
        if self.prerelease != other.prerelease:
            if not self.prerelease or not other.prerelease:
                return bool(self.prerelease)
            for left, right in zip(self.prerelease, other.prerelease):
                if left == right:
                    continue
                left_numeric, right_numeric = left.isdigit(), right.isdigit()
                if left_numeric and right_numeric:
                    return int(left) < int(right)
                if left_numeric != right_numeric:
                    return left_numeric
                return left < right
            return len(self.prerelease) < len(other.prerelease)
        return False

    def __repr__(self):
        return f'SemVer({self.value!r})'


def manifest_version(path, section):
    if tomllib is not None:
        with path.open('rb') as handle:
            document = tomllib.load(handle)
        value = document
        for component in section.split('.'):
            value = value[component]
        return value['version']
    # The fallback intentionally supports only the two literal Cargo fields used here.
    current_section = None
    for line in path.read_text(encoding='utf-8').splitlines():
        heading = re.fullmatch(r'\s*\[([^\]]+)]\s*(?:#.*)?', line)
        if heading:
            current_section = heading.group(1).strip()
            continue
        if current_section == section:
            match = re.fullmatch(r'\s*version\s*=\s*([\"\'])([^\"\']+)\1\s*(?:#.*)?', line)
            if match:
                return match.group(2)
    raise ValueError(f'No literal version in [{section}] of {path}')


def package_versions(root=ROOT):
    desktop = manifest_version(root / 'crates/semweft-desktop/Cargo.toml', 'package')
    engine = manifest_version(root / 'Cargo.toml', 'workspace.package')
    SemVer(desktop)
    SemVer(engine)
    return desktop, engine


def source_provenance(root=ROOT):
    def git(*args):
        return subprocess.run(['git', '-c', 'core.fsmonitor=false', *args], cwd=root,
                              capture_output=True, text=True, check=False)

    revision_result = git('rev-parse', '--verify', 'HEAD^{commit}')
    if revision_result.returncode:
        return {'revision': None, 'dirty': True, 'status': 'no_commit', 'commit_count': None}
    revision = revision_result.stdout.strip()
    status_result = git('status', '--porcelain=v1', '--untracked-files=all', '--')
    if status_result.returncode:
        return {'revision': revision, 'dirty': True, 'status': 'unknown', 'commit_count': None}
    dirty = bool(status_result.stdout)
    count_result = git('rev-list', '--count', 'HEAD')
    try:
        count = int(count_result.stdout.strip()) if count_result.returncode == 0 else None
    except ValueError:
        count = None
    if count is not None and count < 1:
        count = None
    return {'revision': revision, 'dirty': dirty, 'status': 'dirty' if dirty else 'clean',
            'commit_count': count}


def resolve_build_number(build_number, source, developer_id_release=False):
    if build_number is not None:
        value = str(build_number)
        if not re.fullmatch(r'[1-9][0-9]*', value):
            raise SystemExit('Use a positive, non-zero-padded build number.')
        return value, 'explicit'
    if developer_id_release:
        raise SystemExit('Developer ID releases require an explicit, monotonically increasing --build-number.')
    count = source.get('commit_count')
    if count is None:
        raise SystemExit('A preview without a source commit requires an explicit --build-number.')
    return str(count), 'git_commit_count'


def ensure_source_stable(initial, final, developer_id_release=False):
    if developer_id_release and (final['dirty'] or not final['revision']):
        raise SystemExit('The source tree became dirty or lost HEAD during a Developer ID release.')
    if (final['revision'] != initial['revision'] or final['dirty'] != initial['dirty'] or
            final['status'] != initial['status']):
        raise RuntimeError('Source state changed during the build; retry instead of publishing ambiguous provenance.')


def file_digest(path):
    checksum = hashlib.sha256()
    with path.open('rb') as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b''):
            checksum.update(chunk)
    return {'sha256': checksum.hexdigest(), 'size_bytes': path.stat().st_size}


def dependency_locks(root=ROOT):
    return {name: file_digest(root / name) for name in
            ('Cargo.lock', 'crates/semweft-desktop/Cargo.lock')}


def write_json(path, payload):
    path.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + '\n')


def exists(path):
    return path.exists() or path.is_symlink()


def publish(staging, publications):
    """Publish a related app/archive/manifest set, restoring old outputs on failure."""
    records = []
    try:
        for source, destination in publications:
            record = {'source': source, 'destination': destination,
                      'backup': staging / f'previous-{len(records)}', 'old': False, 'new': False}
            records.append(record)
            if exists(destination):
                destination.replace(record['backup'])
                record['old'] = True
            source.replace(destination)
            record['new'] = True
    except BaseException as error:
        rollback_errors = []
        for record in reversed(records):
            try:
                if record['new'] and exists(record['destination']):
                    record['destination'].replace(record['source'])
                if record['old'] and exists(record['backup']):
                    record['backup'].replace(record['destination'])
            except OSError as rollback_error:
                rollback_errors.append(str(rollback_error))
        if rollback_errors:
            raise RuntimeError('Publication failed and rollback was incomplete: ' + '; '.join(rollback_errors)) from error
        raise


def create_archive(application, archive):
    archive.unlink(missing_ok=True)
    subprocess.run(['ditto', '-c', '-k', '--sequesterRsrc', '--keepParent',
                    str(application), str(archive)], check=True)


def build(workspace=None, release=False, sign_identity=None, notary_profile=None, app_version=None, build_number=None):
    if sys.platform != 'darwin':
        raise SystemExit('The GPUI preview currently supports macOS with Xcode Command Line Tools.')
    desktop_version, engine_version = package_versions()
    app_version = desktop_version if app_version is None else app_version
    semantic_version = SemVer(app_version)
    if notary_profile and (not release or not sign_identity or sign_identity == '-'):
        raise SystemExit('Notarization requires --release and a Developer ID --sign-identity.')
    developer_id = bool(sign_identity and sign_identity != '-')
    developer_id_release = release and developer_id
    source = source_provenance()
    if developer_id_release and (source['dirty'] or not source['revision']):
        raise SystemExit('Developer ID releases require a clean source tree with a committed HEAD.')
    build_number, build_number_source = resolve_build_number(build_number, source, developer_id_release)
    if build_number_source == 'git_commit_count':
        print(f'Preview build number {build_number} derived from the Git commit count; use --build-number for releases.',
              file=sys.stderr)

    profile = ['--release'] if release else []
    subprocess.run(['cargo', 'build', '--locked', *profile, '-p', 'semweft-cli', '--features', 'go-experimental,web-experimental'], cwd=ROOT, check=True)
    subprocess.run(['cargo', 'build', '--locked', *profile, '--manifest-path', str(MANIFEST)], cwd=ROOT, check=True)
    target = 'release' if release else 'debug'
    binary = ROOT / f'crates/semweft-desktop/target/{target}/semweft-desktop'
    subprocess.run([str(binary), '--check-text'], cwd=ROOT, check=True)
    from export_preview import demo
    example = demo()
    engine = ROOT / f'target/{target}/semweft'
    BUILD.mkdir(parents=True, exist_ok=True)
    subprocess.run([str(binary), '--capture', str(workspace or example), str(BUILD / 'data.json')], cwd=ROOT, check=True,
                   env={**os.environ, 'SEMWEFT_ENGINE': str(engine)})
    subprocess.run([str(binary), '--check-data', str(BUILD / 'data.json')], cwd=ROOT, check=True)

    with tempfile.TemporaryDirectory(prefix='.semweft-publish-', dir=BUILD) as directory:
        staging = Path(directory)
        staged_app = staging / APP.name
        resources = staged_app / 'Contents/Resources'
        executable = staged_app / 'Contents/MacOS/SemweftPreview'
        executable.parent.mkdir(parents=True)
        resources.mkdir(parents=True)
        shutil.copy2(binary, executable)
        shutil.copy2(engine, executable.parent / 'semweft')
        shutil.copytree(example, resources / 'example-workspace', ignore=shutil.ignore_patterns('target'))
        shutil.copytree(ROOT / 'crates/semweft-desktop/licenses', resources / 'licenses')
        write_json(resources / 'config.json', {'workspace': str(workspace) if workspace else None})
        with (staged_app / 'Contents/Info.plist').open('wb') as handle:
            plistlib.dump({
                'CFBundleExecutable': 'SemweftPreview', 'CFBundleIdentifier': 'local.semweft.preview',
                'CFBundleName': 'Semweft Preview', 'CFBundleDisplayName': 'Semweft Preview',
                'CFBundlePackageType': 'APPL', 'CFBundleShortVersionString': '.'.join(map(str, semantic_version.core)),
                SEMANTIC_VERSION_KEY: app_version, 'CFBundleVersion': build_number,
                'NSHighResolutionCapable': True, 'NSPrincipalClass': 'NSApplication',
                'LSMinimumSystemVersion': '13.0',
            }, handle)
        signature = ['--options', 'runtime', '--timestamp'] if developer_id else ['--timestamp=none']
        for target_path in [executable.parent / 'semweft', executable, staged_app]:
            subprocess.run(['codesign', '--force', '--sign', sign_identity or '-', *signature, str(target_path)], check=True)
        subprocess.run(['codesign', '--verify', '--deep', '--strict', str(staged_app)], check=True)

        staged_archive = staging / 'Semweft-macOS.zip'
        create_archive(staged_app, staged_archive)
        if notary_profile:
            subprocess.run(['xcrun', 'notarytool', 'submit', str(staged_archive), '--keychain-profile', notary_profile, '--wait'], check=True)
            subprocess.run(['xcrun', 'stapler', 'staple', str(staged_app)], check=True)
            subprocess.run(['xcrun', 'stapler', 'validate', str(staged_app)], check=True)
            subprocess.run(['spctl', '--assess', '--type', 'execute', str(staged_app)], check=True)
            create_archive(staged_app, staged_archive)

        final_source = source_provenance()
        ensure_source_stable(source, final_source, developer_id_release)
        source = final_source
        with (staged_app / 'Contents/Info.plist').open('rb') as handle:
            actual_plist = plistlib.load(handle)
        expected_short = '.'.join(map(str, semantic_version.core))
        if (actual_plist.get('CFBundleShortVersionString') != expected_short or
                actual_plist.get(SEMANTIC_VERSION_KEY) != app_version or
                actual_plist.get('CFBundleVersion') != build_number):
            raise RuntimeError('The signed application plist does not match the requested release version.')
        archive_digest = file_digest(staged_archive)
        metadata = {
            'schema_version': '0.2', 'app_version': app_version, 'build_number': build_number,
            'platform': 'macos', 'architecture': platform.machine(), 'minimum_macos': '13.0',
            'archive': 'Semweft-macOS.zip', 'sha256': archive_digest['sha256'],
            'size_bytes': archive_digest['size_bytes'],
            'signature': 'developer_id' if developer_id else 'ad_hoc',
            'notarized': bool(notary_profile), 'build_profile': target,
            'build_number_source': build_number_source,
            'release_channel': 'developer_id_release' if developer_id_release else
                               ('developer_id_preview' if developer_id else 'ad_hoc_preview'),
            'source': source, 'desktop_version': desktop_version, 'engine_version': engine_version,
            'dependency_locks': dependency_locks(),
        }
        staged_metadata = staging / 'release.json'
        write_json(staged_metadata, metadata)
        archive = BUILD / 'Semweft-macOS.zip'
        publish(staging, [(staged_app, APP), (staged_archive, archive), (staged_metadata, BUILD / 'release.json')])
        print(APP)
        print(archive)
    return APP


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--workspace', type=Path, help='Rust / Go / TS-JS project; defaults to an isolated example')
    parser.add_argument('--release', action='store_true', help='Build optimized desktop and bundled engine')
    parser.add_argument('--sign-identity', help='Developer ID identity available in the local keychain')
    parser.add_argument('--notary-profile', help='Explicitly submit to Apple using this notarytool keychain profile')
    parser.add_argument('--app-version', help='SemVer 2.0; defaults to the semweft-desktop Cargo package version')
    parser.add_argument('--build-number', help='Positive release sequence; previews default to the Git commit count')
    args = parser.parse_args()
    try:
        build(args.workspace.resolve() if args.workspace else None, args.release, args.sign_identity, args.notary_profile, args.app_version, args.build_number)
    except (OSError, ValueError, RuntimeError, subprocess.CalledProcessError) as error:
        parser.exit(1, str(error) + '\n')
