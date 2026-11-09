#!/usr/bin/env python3
"""Discover desktop Python tests without hiding discovery or test failures."""

from pathlib import Path
import sys
import unittest


REPOSITORY_ROOT = Path(__file__).resolve().parents[2]
DESKTOP_ROOT = REPOSITORY_ROOT / "crates" / "semweft-desktop"
TEST_PATTERN = "test_*.py"

# Match `python -m unittest` from the repository root, even though this runner
# itself is executed by path from .github/scripts.
sys.path.insert(0, str(REPOSITORY_ROOT))


def discoverable_test_files() -> list[Path]:
    return sorted(
        path
        for path in DESKTOP_ROOT.rglob(TEST_PATTERN)
        if "target" not in path.parts and "__pycache__" not in path.parts
    )


def main() -> int:
    test_files = discoverable_test_files()
    suite = unittest.TestSuite()

    if test_files:
        # Discover each file from its own directory. The desktop scripts directory
        # is intentionally not a Python package, so recursive discovery from the
        # desktop root would skip it on supported Python versions.
        for path in test_files:
            suite.addTests(
                unittest.defaultTestLoader.discover(
                    start_dir=str(path.parent),
                    pattern=path.name,
                )
            )
    else:
        # Exercise discovery even before the first test lands, but do not treat
        # Python 3.12+'s empty-suite result as a failure until test files exist.
        suite = unittest.defaultTestLoader.discover(
            start_dir=str(DESKTOP_ROOT),
            pattern=TEST_PATTERN,
        )

    if suite.countTestCases() == 0:
        if test_files:
            print(
                "::error::Desktop Python test files exist, but unittest discovery "
                "found no tests:",
                file=sys.stderr,
            )
            for path in test_files:
                print(path.relative_to(REPOSITORY_ROOT), file=sys.stderr)
            return 1

        print(
            "::notice::No desktop Python test files found; the empty discovery "
            "run is allowed until tests are added."
        )
        return 0

    result = unittest.TextTestRunner(verbosity=2).run(suite)
    return 0 if result.wasSuccessful() else 1


if __name__ == "__main__":
    raise SystemExit(main())
