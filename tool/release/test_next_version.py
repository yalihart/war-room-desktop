#!/usr/bin/env python3
"""Unit tests for next_version.py and stamp_version.py. Run from the repository root:

    python3 tool/release/test_next_version.py
"""
from __future__ import annotations

import os
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(Path(__file__).resolve().parent))

import next_version  # noqa: E402
import stamp_version  # noqa: E402


class NextVersionTests(unittest.TestCase):
    def test_first_release_is_the_crate_version(self):
        self.assertEqual(next_version.next_version("0.1.0", []), "0.1.0")

    def test_first_release_matches_whatever_the_crate_says(self):
        self.assertEqual(next_version.next_version("1.2.3", []), "1.2.3")

    def test_each_later_change_bumps_the_patch(self):
        self.assertEqual(next_version.next_version("0.1.0", ["v0.1.0"]), "0.1.1")
        self.assertEqual(next_version.next_version("0.1.0", ["v0.1.0", "v0.1.1"]), "0.1.2")

    def test_patch_bump_is_numeric_not_textual(self):
        self.assertEqual(next_version.next_version("0.1.0", ["v0.1.9"]), "0.1.10")
        self.assertEqual(next_version.next_version("0.9.0", ["v0.9.9"]), "0.9.10")

    def test_manual_crate_bump_above_latest_release_wins(self):
        self.assertEqual(next_version.next_version("0.2.0", ["v0.1.5"]), "0.2.0")
        self.assertEqual(next_version.next_version("1.0.0", ["v0.9.9"]), "1.0.0")

    def test_crate_equal_to_latest_still_bumps(self):
        self.assertEqual(next_version.next_version("0.2.0", ["v0.2.0"]), "0.2.1")

    def test_crate_behind_latest_does_not_go_backwards(self):
        self.assertEqual(next_version.next_version("0.1.0", ["v0.3.4"]), "0.3.5")

    def test_highest_release_wins_even_if_the_list_is_unsorted(self):
        self.assertEqual(
            next_version.next_version("0.1.0", ["v0.1.2", "v0.1.0", "v0.1.10", "v0.1.9"]),
            "0.1.11",
        )

    def test_leading_v_is_optional_on_published_tags(self):
        self.assertEqual(next_version.next_version("0.1.0", ["0.1.0"]), "0.1.1")

    def test_a_prerelease_tag_occupies_its_numeric_core(self):
        self.assertEqual(next_version.next_version("0.1.0", ["v0.1.0-rc.1"]), "0.1.1")

    def test_unrelated_tags_are_ignored(self):
        self.assertEqual(next_version.next_version("0.1.0", ["nightly", "latest"]), "0.1.0")

    def test_duplicate_listings_of_the_same_release_and_tag(self):
        self.assertEqual(next_version.next_version("0.1.0", ["v0.1.0", "v0.1.0"]), "0.1.1")

    def test_occupied_manual_bump_advances_to_the_next_free_patch(self):
        # Crate raised to 0.2.0, but v0.2.0 already exists: do not reuse it.
        self.assertEqual(next_version.next_version("0.2.0", ["v0.1.5", "v0.2.0"]), "0.2.1")

    def test_rejects_a_crate_version_that_is_not_xyz(self):
        for bad in ["", "1", "1.2", "1.2.3.4", "0.1.0-rc.1", "v0.1.0", "01.0.0"]:
            with self.assertRaises(ValueError, msg=bad):
                next_version.next_version(bad, [])

    def test_cli_explicit_inputs(self):
        from io import StringIO
        from unittest.mock import patch

        buf = StringIO()
        with patch("sys.stdout", buf):
            rc = next_version.main(["--crate", "0.1.0", "--published", "v0.1.0"])
        self.assertEqual(rc, 0)
        self.assertEqual(buf.getvalue().strip(), "0.1.1")

    def test_reads_the_repository_crate_version(self):
        self.assertEqual(next_version.read_crate_version(str(ROOT / "Cargo.toml")), "0.1.0")


class StampVersionTests(unittest.TestCase):
    def test_stamp_rewrites_workspace_version_and_lockfile_members_only(self):
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp)
            shutil.copy(ROOT / "Cargo.toml", dest / "Cargo.toml")
            shutil.copy(ROOT / "Cargo.lock", dest / "Cargo.lock")
            for member in [
                "crates/warroom",
                "crates/warroom-core",
                "crates/warroom-persist",
                "crates/warroom-security",
                "crates/warroom-update",
            ]:
                (dest / member).mkdir(parents=True)
                shutil.copy(ROOT / member / "Cargo.toml", dest / member / "Cargo.toml")

            names = stamp_version.workspace_member_names(dest)
            self.assertEqual(
                names,
                [
                    "warroom-core",
                    "warroom-persist",
                    "warroom-security",
                    "warroom-update",
                    "warroom",
                ],
            )
            stamp_version.stamp_cargo_toml(dest / "Cargo.toml", "0.1.7")
            stamp_version.stamp_cargo_lock(dest / "Cargo.lock", names, "0.1.7")

            self.assertEqual(next_version.read_crate_version(str(dest / "Cargo.toml")), "0.1.7")
            lock = (dest / "Cargo.lock").read_text(encoding="utf-8")
            for name in names:
                block = _lock_package(lock, name)
                self.assertIn('version = "0.1.7"', block, name)
                self.assertNotIn('version = "0.1.0"', block, name)
            # A third-party crate that happens to be 0.1.0 must keep its own version.
            self.assertIn('name = "adler2"\nversion = "2.0.1"', lock)


def _lock_package(lock: str, name: str) -> str:
    marker = f'name = "{name}"\n'
    start = lock.index(marker)
    end = lock.find("\n[[package]]", start)
    return lock[start:] if end < 0 else lock[start:end]


if __name__ == "__main__":
    os.chdir(ROOT)
    unittest.main()
