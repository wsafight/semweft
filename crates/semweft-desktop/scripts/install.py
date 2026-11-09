#!/usr/bin/env python3
"""Install a verified local macOS release, retaining one version for rollback."""
import argparse
import functools
import hashlib
import hmac
import json
import os
from pathlib import Path, PurePosixPath
import plistlib
import re
import stat
import subprocess
import sys
import tempfile
import unicodedata
import zipfile

SEMANTIC_VERSION_KEY = 'CFBundleSemweftVersion'
MAX_ENTRIES = 50000
MAX_BYTES = 2 * 1024 * 1024 * 1024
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


def build_number(value):
    value = str(value)
    if not re.fullmatch(r'[1-9][0-9]*', value):
        raise ValueError('CFBundleVersion must be a positive, non-zero-padded integer.')
    return int(value)


def validate_tree(root, enforce_limits=False):
    if root.is_symlink() or not root.is_dir():
        raise ValueError('Application must be a real directory, not a symbolic link.')
    entries = 0
    total_size = 0
    for directory, names, files in os.walk(root, followlinks=False):
        for name in [*names, *files]:
            path = Path(directory) / name
            mode = path.lstat().st_mode
            if stat.S_ISLNK(mode) or not (stat.S_ISDIR(mode) or stat.S_ISREG(mode)):
                raise ValueError('Application contains a symbolic link or unsupported file type.')
            entries += 1
            if stat.S_ISREG(mode):
                total_size += path.stat().st_size
            if enforce_limits and (entries > MAX_ENTRIES or total_size > MAX_BYTES):
                raise ValueError('Extracted archive exceeds installation limits.')


def verify(application, team_id, allow_ad_hoc):
    validate_tree(application)
    subprocess.run(['codesign', '--verify', '--deep', '--strict', str(application)], check=True)
    result = subprocess.run(['codesign', '--display', '--verbose=4', str(application)], check=True, capture_output=True, text=True)
    team = next((line.partition('=')[2] for line in result.stderr.splitlines() if line.startswith('TeamIdentifier=')), None)
    if team_id and team != team_id:
        raise ValueError('The application does not match the expected signing team.')
    ad_hoc = team in (None, 'not set')
    if ad_hoc and not allow_ad_hoc:
        raise ValueError('Set --team-id to a trusted Developer ID team; local preview testing requires --allow-ad-hoc.')
    if not team_id and not allow_ad_hoc:
        raise ValueError('Set --team-id to a trusted Developer ID team; local preview testing requires --allow-ad-hoc.')
    if not ad_hoc:
        subprocess.run(['spctl', '--assess', '--type', 'execute', str(application)], check=True)
    plist = application / 'Contents/Info.plist'
    if plist.is_symlink() or not plist.is_file():
        raise ValueError('The application has no real Info.plist.')
    with plist.open('rb') as handle:
        metadata = plistlib.load(handle)
    if metadata.get('CFBundleIdentifier') != 'local.semweft.preview':
        raise ValueError('This is not a Semweft desktop application.')
    if metadata.get('CFBundleExecutable') != 'SemweftPreview':
        raise ValueError('The application has an unexpected bundle executable.')
    executable = application / 'Contents/MacOS/SemweftPreview'
    if executable.is_symlink() or not executable.is_file():
        raise ValueError('The application bundle executable is missing or unsafe.')
    version(metadata)  # Validate both Apple plist fields and the full semantic version.
    return metadata


def version(metadata):
    short = metadata.get('CFBundleShortVersionString')
    if not isinstance(short, str):
        raise ValueError('CFBundleShortVersionString is missing.')
    short_version = SemVer(short)
    if short_version.prerelease or short_version.build:
        raise ValueError('CFBundleShortVersionString must contain only a numeric major.minor.patch core.')
    raw = metadata.get(SEMANTIC_VERSION_KEY, short)
    semantic = SemVer(raw)
    if semantic.core != short_version.core:
        raise ValueError('The semantic version and CFBundleShortVersionString disagree.')
    return semantic, build_number(metadata.get('CFBundleVersion', '0'))


def ensure_upgrade(incoming, existing):
    if version(incoming) <= version(existing):
        raise ValueError('Upgrade must have a newer semantic version/build; use --rollback for the previous version.')


def archive_path(entry):
    """Return a safe normalized path, rejecting aliases before extraction."""
    name = entry.filename
    if not name or '\x00' in name or '\\' in name or name.startswith('/'):
        raise ValueError('Archive contains an unsafe path.')
    raw_parts = name.split('/')
    directory_entry = name.endswith('/')
    if directory_entry:
        raw_parts.pop()
    if not raw_parts or any(part in ('', '.', '..') for part in raw_parts):
        raise ValueError('Archive contains an unsafe path.')
    path = PurePosixPath(*raw_parts)
    if path.is_absolute() or '..' in path.parts:
        raise ValueError('Archive contains an unsafe path.')
    mode = entry.external_attr >> 16
    file_type = stat.S_IFMT(mode)
    if stat.S_ISLNK(mode) or file_type not in (0, stat.S_IFREG, stat.S_IFDIR):
        raise ValueError('Archive contains a symbolic link or unsupported file type.')
    if file_type == stat.S_IFDIR and not directory_entry:
        raise ValueError('Archive contains a malformed directory entry.')
    if directory_entry and file_type not in (0, stat.S_IFDIR):
        raise ValueError('Archive contains a malformed directory entry.')
    if entry.flag_bits & 0x1:
        raise ValueError('Encrypted archive entries are not supported.')
    if entry.file_size < 0 or entry.compress_size < 0:
        raise ValueError('Archive contains an invalid size.')
    return path


def validate_archive(package):
    entries = package.infolist()
    if not entries or len(entries) > MAX_ENTRIES:
        raise ValueError('Archive is empty or exceeds the entry limit.')
    total_size = 0
    compressed_size = 0
    seen = set()
    files = set()
    for entry in entries:
        path = archive_path(entry)
        total_size += entry.file_size
        compressed_size += entry.compress_size
        if total_size > MAX_BYTES or compressed_size > MAX_BYTES:
            raise ValueError('Archive exceeds installation limits.')
        # APFS commonly ignores case and normalizes Unicode; reject aliases on every filesystem.
        key = unicodedata.normalize('NFC', str(path)).casefold()
        if key in seen:
            raise ValueError('Archive contains duplicate or aliased paths.')
        seen.add(key)
        if not entry.is_dir():
            files.add(key)
    for key in seen:
        parts = key.split('/')
        if any('/'.join(parts[:index]) in files for index in range(1, len(parts))):
            raise ValueError('Archive contains a file/directory path collision.')
    bad = package.testzip()
    if bad is not None:
        raise ValueError(f'Archive entry failed its CRC check: {bad}')


def validate_release_archive_metadata(metadata, archive_name, digest, size):
    if not isinstance(metadata, dict):
        raise ValueError('Release metadata must be a JSON object.')
    if not isinstance(digest, str) or not re.fullmatch(r'[0-9a-fA-F]{64}', digest):
        raise ValueError('A trusted SHA-256 digest is required.')
    declared_digest = metadata.get('sha256')
    if not isinstance(declared_digest, str) or not hmac.compare_digest(declared_digest.lower(), digest.lower()):
        raise ValueError('Release metadata digest does not match the verified archive.')
    declared_size = metadata.get('size_bytes')
    if isinstance(declared_size, bool) or not isinstance(declared_size, int) or declared_size != size:
        raise ValueError('Release metadata size does not match the verified archive.')
    if metadata.get('archive') != archive_name:
        raise ValueError('Release metadata archive name does not match the supplied archive.')


def validate_release_metadata(metadata, plist, archive_name, digest, size):
    """Cross-check optional metadata; never use it as the archive's trust root."""
    validate_release_archive_metadata(metadata, archive_name, digest, size)
    actual_version = plist.get(SEMANTIC_VERSION_KEY, plist.get('CFBundleShortVersionString'))
    if metadata.get('app_version') != actual_version or str(metadata.get('build_number')) != str(plist.get('CFBundleVersion')):
        raise ValueError('Release metadata does not match the signed application plist.')


def activate(candidate, destination, backup, staging):
    rollback = candidate == backup
    displaced = staging / 'previous.app' if rollback else backup
    older = staging / 'older.app'
    moved_older = False
    moved_destination = False
    activated = False
    try:
        if not rollback and backup.exists() and destination.exists():
            backup.rename(older)
            moved_older = True
        if destination.exists():
            destination.rename(displaced)
            moved_destination = True
        candidate.rename(destination)
        activated = True
        if rollback and moved_destination:
            displaced.rename(backup)
            moved_destination = False
    except BaseException as error:
        rollback_errors = []
        for source, target, condition in (
                (destination, candidate, activated),
                (displaced, destination, moved_destination),
                (older, backup, moved_older)):
            if not condition:
                continue
            try:
                source.rename(target)
            except OSError as rollback_error:
                rollback_errors.append(str(rollback_error))
        if rollback_errors:
            raise RuntimeError('Installation failed and restoring the existing application also failed: ' +
                               '; '.join(rollback_errors)) from error
        raise


def load_release_json(path):
    path = path.expanduser()
    if path.stat().st_size > 1024 * 1024:
        raise ValueError('Release metadata exceeds the size limit.')
    with path.open(encoding='utf-8') as handle:
        metadata = json.load(handle)
    if not isinstance(metadata, dict):
        raise ValueError('Release metadata must be a JSON object.')
    return metadata


def install(archive, checksum, destination, team_id=None, allow_ad_hoc=False, rollback=False, release_json=None):
    if sys.platform != 'darwin':
        raise ValueError('This installer requires macOS.')
    destination = destination.expanduser().absolute()
    if destination.suffix != '.app' or destination.is_symlink():
        raise ValueError('Destination must be a real .app path.')
    destination.parent.mkdir(parents=True, exist_ok=True)
    backup = destination.with_name(destination.stem + '.previous.app')
    if backup.is_symlink():
        raise ValueError('Backup must not be a symbolic link.')
    lock_path = destination.with_suffix('.install.lock')
    import fcntl
    with lock_path.open('a') as lock, tempfile.TemporaryDirectory(prefix='.semweft-install-', dir=destination.parent) as directory:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        staging = Path(directory)
        if rollback:
            if release_json is not None:
                raise ValueError('--release-json does not apply to rollback.')
            verify(backup, team_id, allow_ad_hoc)
            if destination.exists():
                verify(destination, team_id, allow_ad_hoc)
            activate(backup, destination, backup, staging)
        else:
            if archive is None or not isinstance(checksum, str) or not re.fullmatch(r'[0-9a-fA-F]{64}', checksum):
                raise ValueError('Install requires --archive and its trusted 64-digit hexadecimal --sha256 digest.')
            release_metadata = load_release_json(release_json) if release_json is not None else None
            digest = hashlib.sha256()
            size = 0
            frozen = staging / 'release.zip'
            with archive.expanduser().open('rb') as source, frozen.open('wb') as target:
                for chunk in iter(lambda: source.read(1024 * 1024), b''):
                    digest.update(chunk)
                    size += len(chunk)
                    if size > MAX_BYTES:
                        raise ValueError('Archive exceeds installation limits.')
                    target.write(chunk)
            actual_digest = digest.hexdigest()
            if not hmac.compare_digest(actual_digest, checksum.lower()):
                raise ValueError('Archive checksum mismatch.')
            if release_metadata is not None:
                # Only consistency checks use release.json; the trusted digest came from --sha256.
                validate_release_archive_metadata(release_metadata, archive.name, actual_digest, size)
            with zipfile.ZipFile(frozen) as package:
                validate_archive(package)
            unpacked = staging / 'unpacked'
            unpacked.mkdir()
            subprocess.run(['ditto', '-x', '-k', str(frozen), str(unpacked)], check=True)
            validate_tree(unpacked, enforce_limits=True)
            applications = [path for path in unpacked.iterdir() if path.is_dir() and path.suffix.lower() == '.app']
            if len(applications) != 1:
                raise ValueError('Archive must contain exactly one application.')
            candidate = applications[0]
            incoming = verify(candidate, team_id, allow_ad_hoc)
            if release_metadata is not None:
                validate_release_metadata(release_metadata, incoming, archive.name, actual_digest, size)
            if destination.exists():
                existing = verify(destination, team_id, allow_ad_hoc)
                ensure_upgrade(incoming, existing)
            activate(candidate, destination, backup, staging)
        print(destination)
        if backup.exists():
            print('Rollback available:', backup)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--archive', type=Path)
    parser.add_argument('--sha256', help='Trusted archive digest; never inferred from release.json')
    parser.add_argument('--release-json', type=Path, help='Optionally cross-check release metadata against the archive and signed plist')
    parser.add_argument('--destination', type=Path, default=Path('/Applications/Semweft Preview.app'))
    parser.add_argument('--team-id')
    parser.add_argument('--allow-ad-hoc', action='store_true', help='Explicitly allow local preview builds for development testing')
    parser.add_argument('--rollback', action='store_true')
    options = parser.parse_args()
    try:
        install(options.archive, options.sha256, options.destination, options.team_id, options.allow_ad_hoc,
                options.rollback, options.release_json)
    except (OSError, ValueError, subprocess.CalledProcessError, zipfile.BadZipFile, json.JSONDecodeError) as error:
        parser.exit(1, str(error) + '\n')
