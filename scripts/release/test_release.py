"""Tests for the release tooling.

Run with:

    python3 -m unittest discover -s scripts/release -p 'test_*.py'

The planning tests drive a real git repository through subprocess instead of
mocking git, because the point of the tool is its behaviour on actual commit
history.
"""

from __future__ import annotations

import hashlib
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import release  # noqa: E402

SCRIPT = Path(__file__).resolve().parent / "release.py"


class ParseTagTests(unittest.TestCase):
    def test_accepts_semver_tags(self):
        self.assertEqual(release.parse_tag("v0.1.0"), (0, 1, 0))
        self.assertEqual(release.parse_tag("v12.34.56"), (12, 34, 56))

    def test_rejects_malformed_tags(self):
        for tag in ["0.1.0", "v1.2", "v1.2.3.4", "v1.2.3-rc.1", "v01.2.3", "v1.2.x", "release-1"]:
            with self.subTest(tag=tag):
                with self.assertRaises(release.ReleaseError):
                    release.parse_tag(tag)

    def test_actual_bump(self):
        self.assertEqual(release.actual_bump("v1.2.3", "v2.0.0"), "major")
        self.assertEqual(release.actual_bump("v1.2.3", "v1.3.0"), "minor")
        self.assertEqual(release.actual_bump("v1.2.3", "v1.2.4"), "patch")
        self.assertEqual(release.actual_bump("v1.2.3", "v1.2.3"), "none")


class CommitParsingTests(unittest.TestCase):
    def test_parses_conventional_commit(self):
        commit = release.parse_commit("a" * 40, "feat(escrow): add sweep", "")
        self.assertEqual(commit.type, "feat")
        self.assertEqual(commit.scope, "escrow")
        self.assertEqual(commit.description, "add sweep")
        self.assertFalse(commit.breaking)

    def test_bang_marks_breaking(self):
        commit = release.parse_commit("a" * 40, "feat(api)!: drop legacy field", "")
        self.assertTrue(commit.breaking)
        self.assertEqual(commit.breaking_notes, ("declared breaking in the subject",))

    def test_breaking_change_footer(self):
        body = "Rewrote settlement.\n\nBREAKING CHANGE: `release_term` now takes an index."
        commit = release.parse_commit("a" * 40, "refactor: settlement", body)
        self.assertTrue(commit.breaking)
        self.assertIn("`release_term` now takes an index", commit.breaking_notes[0])

    def test_breaking_change_hyphen_footer(self):
        commit = release.parse_commit("a" * 40, "fix: tweak", "BREAKING-CHANGE: ids are u64")
        self.assertTrue(commit.breaking)

    def test_non_conventional_commit_is_other(self):
        commit = release.parse_commit("a" * 40, "Merge pull request #1", "")
        self.assertEqual(commit.type, "other")
        self.assertEqual(commit.description, "Merge pull request #1")


class BumpTests(unittest.TestCase):
    def commits(self, *subjects):
        return [
            release.parse_commit(f"{index:040d}", subject, "")
            for index, subject in enumerate(subjects)
        ]

    def test_fix_is_patch(self):
        self.assertEqual(release.required_bump(self.commits("fix(escrow): guard amount")), "patch")

    def test_feat_is_minor(self):
        self.assertEqual(release.required_bump(self.commits("feat: add settleable view")), "minor")

    def test_breaking_is_major(self):
        self.assertEqual(
            release.required_bump(self.commits("feat!: replace grant ids")), "major"
        )
        self.assertEqual(
            release.required_bump(
                [release.parse_commit("c" * 40, "fix: x", "BREAKING CHANGE: y")]
            ),
            "major",
        )

    def test_non_releasing_types_are_none(self):
        self.assertEqual(
            release.required_bump(self.commits("docs: fix typo", "test: add case", "ci: bump")),
            "none",
        )

    def test_strongest_bump_wins(self):
        self.assertEqual(
            release.required_bump(self.commits("fix: a", "feat: b", "docs: c")), "minor"
        )
        self.assertEqual(release.required_bump([]), "none")


class ChangelogTests(unittest.TestCase):
    def test_sections_and_links(self):
        plan = release.Plan(
            tag="v0.2.0",
            version="0.2.0",
            previous_tag="v0.1.0",
            actual_bump="minor",
            required_bump="minor",
            commits=[
                release.parse_commit("a" * 40, "feat(escrow): add sweep", ""),
                release.parse_commit("b" * 40, "fix: refund rounding", ""),
                release.parse_commit("c" * 40, "docs: readme", ""),
            ],
        )
        changelog = release.render_changelog(plan, "https://github.com/tetedu/tuitio-contract")
        self.assertIn("# 0.2.0", changelog)
        self.assertIn("Changes since v0.1.0", changelog)
        self.assertIn("https://github.com/tetedu/tuitio-contract/compare/v0.1.0...v0.2.0", changelog)
        self.assertIn("### Features", changelog)
        self.assertIn("### Bug fixes", changelog)
        self.assertIn("### Documentation", changelog)
        self.assertIn("**escrow:** add sweep", changelog)
        self.assertIn(f"[{'a' * 7}](https://github.com/tetedu/tuitio-contract/commit/", changelog)

    def test_breaking_section_lists_note(self):
        plan = release.Plan(
            tag="v1.0.0",
            version="1.0.0",
            previous_tag="v0.9.0",
            actual_bump="major",
            required_bump="major",
            commits=[release.parse_commit("c" * 40, "feat!: drop sweep v1", "")],
        )
        changelog = release.render_changelog(plan)
        self.assertIn("### Breaking changes", changelog)
        self.assertIn("Declared breaking in the subject", changelog)

    def test_empty_history_says_so(self):
        plan = release.Plan("v1.0.0", "1.0.0", None, "initial", "none", [])
        self.assertIn("No user-visible changes.", release.render_changelog(plan))


class TempRepo:
    """A real git repository with a Cargo workspace manifest."""

    def __init__(self, version: str = "0.2.0", remote: str | None = None):
        self._tmp = tempfile.TemporaryDirectory()
        self.path = Path(self._tmp.name)
        (self.path / "Cargo.toml").write_text(
            f'[workspace]\nmembers = []\n\n[workspace.package]\nversion = "{version}"\n',
            encoding="utf-8",
        )
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.email", "release@example.com")
        self.git("config", "user.name", "Release Test")
        self.git("config", "commit.gpgsign", "false")
        if remote:
            self.git("remote", "add", "origin", remote)
        self.git("add", "Cargo.toml")
        self.git("commit", "-q", "-m", "chore: initial commit")

    def cleanup(self):
        self._tmp.cleanup()

    def git(self, *args: str) -> str:
        result = subprocess.run(
            ["git", *args], cwd=self.path, check=True, capture_output=True, text=True
        )
        return result.stdout

    def commit(self, message: str) -> str:
        self.git("commit", "-q", "--allow-empty", "-m", message)
        return self.git("rev-parse", "HEAD").strip()

    def set_version(self, version: str) -> None:
        (self.path / "Cargo.toml").write_text(
            f'[workspace]\nmembers = []\n\n[workspace.package]\nversion = "{version}"\n',
            encoding="utf-8",
        )
        self.git("add", "Cargo.toml")
        self.git("commit", "-q", "-m", f"chore(release): {version}")

    def tag(self, name: str) -> None:
        self.git("tag", name)

    def plan(self, tag: str, *extra: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            [sys.executable, str(SCRIPT), "plan", "--tag", tag, *extra],
            cwd=self.path,
            capture_output=True,
            text=True,
        )


class PlanIntegrationTests(unittest.TestCase):
    def repo(self, version: str) -> TempRepo:
        repo = TempRepo(version=version)
        self.addCleanup(repo.cleanup)
        return repo

    def test_first_release_accepts_any_tag(self):
        repo = self.repo("0.2.0")
        repo.commit("feat: first feature")
        result = repo.plan("v0.2.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("previous tag:   (none, first release)", result.stdout)
        self.assertIn("required bump:  minor", result.stdout)

    def test_patch_after_fixes_passes(self):
        repo = self.repo("0.1.1")
        repo.commit("fix: guard the batch size")
        repo.tag("v0.1.0")
        repo.commit("fix: refund exactly the remainder")
        result = repo.plan("v0.1.1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("required bump:  patch", result.stdout)
        self.assertIn("actual bump:    patch", result.stdout)

    def test_minor_after_feature_passes(self):
        repo = self.repo("0.2.0")
        repo.tag("v0.1.0")
        repo.commit("feat(escrow): add settleable")
        result = repo.plan("v0.2.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("required bump:  minor", result.stdout)

    def test_major_after_breaking_change_passes(self):
        repo = self.repo("1.0.0")
        repo.tag("v0.1.0")
        repo.commit("feat!: change the grant id type")
        result = repo.plan("v1.0.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("required bump:  major", result.stdout)

    def test_bumping_further_than_required_is_allowed(self):
        repo = self.repo("0.2.0")
        repo.tag("v0.1.0")
        repo.commit("fix: small fix")
        result = repo.plan("v0.2.0")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_feature_shipped_as_patch_is_rejected(self):
        repo = self.repo("0.1.1")
        repo.commit("feat: add a view")
        repo.tag("v0.1.0")
        repo.commit("feat: add another view")
        result = repo.plan("v0.1.1")
        self.assertEqual(result.returncode, 1)
        self.assertIn("require at least minor", result.stderr)
        self.assertIn("feature in", result.stderr)

    def test_breaking_change_shipped_as_minor_is_rejected(self):
        repo = self.repo("0.2.0")
        repo.tag("v0.1.0")
        repo.commit("feat!: replace the payout lookup")
        result = repo.plan("v0.2.0")
        self.assertEqual(result.returncode, 1)
        self.assertIn("require at least major", result.stderr)

    def test_tag_must_match_cargo_version(self):
        repo = self.repo("0.2.0")
        repo.commit("fix: a fix")
        result = repo.plan("v0.3.0")
        self.assertEqual(result.returncode, 1)
        self.assertIn("disagrees with workspace.package.version 0.2.0", result.stderr)

    def test_tag_must_be_newer_than_previous(self):
        repo = self.repo("0.1.0")
        repo.tag("v0.2.0")
        repo.commit("fix: a fix")
        result = repo.plan("v0.1.0")
        self.assertEqual(result.returncode, 1)
        self.assertIn("is not newer than the previous release", result.stderr)

    def test_release_commit_does_not_force_a_bump(self):
        repo = self.repo("0.1.0")
        repo.tag("v0.1.0")
        repo.commit("docs: clarify settlement")
        repo.set_version("0.2.0")
        result = repo.plan("v0.2.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("required bump:  none", result.stdout)

    def test_writes_changelog_and_notes(self):
        repo = self.repo("0.2.0")
        repo.commit("feat: add settleable")
        repo.tag("v0.1.0")
        repo.commit("fix(escrow): keep the grant active")
        repo.tag("v0.2.0")
        changelog = repo.path / "dist" / "CHANGELOG.md"
        notes = repo.path / "dist" / "RELEASE_NOTES.md"
        result = repo.plan("v0.2.0", "--changelog", str(changelog), "--notes-file", str(notes))
        self.assertEqual(result.returncode, 0, result.stderr)
        text = changelog.read_text(encoding="utf-8")
        self.assertIn("# 0.2.0", text)
        self.assertIn("**escrow:** keep the grant active", text)
        notes_text = notes.read_text(encoding="utf-8")
        self.assertIn("## Tuitio contracts v0.2.0", notes_text)
        self.assertIn("institution-registry-v0.2.0.wasm", notes_text)
        self.assertIn("SHA256SUMS", notes_text)


class PackageTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)
        self.wasm_dir = self.root / "wasm"
        self.spec_dir = self.root / "spec"
        self.out_dir = self.root / "dist"
        self.wasm_dir.mkdir()
        self.spec_dir.mkdir()
        for crate, _dashed, _description in release.CONTRACTS:
            (self.wasm_dir / f"{crate}.wasm").write_bytes(b"\0asm\x01\0\0\0" + crate.encode())
            spec = [{"function_v0": {"name": f"{crate}_fn", "inputs": [], "outputs": []}}]
            (self.spec_dir / f"{crate}.spec.json").write_text(json.dumps(spec), encoding="utf-8")
        self.changelog = self.root / "CHANGELOG.md"
        self.changelog.write_text("# 0.2.0\n\n- something\n", encoding="utf-8")

    def package(self, *extra: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "package",
                "--tag",
                "v0.2.0",
                "--wasm-dir",
                str(self.wasm_dir),
                "--spec-dir",
                str(self.spec_dir),
                "--out-dir",
                str(self.out_dir),
                *extra,
            ],
            capture_output=True,
            text=True,
        )

    def test_names_assets_with_the_version(self):
        result = self.package("--changelog", str(self.changelog))
        self.assertEqual(result.returncode, 0, result.stderr)
        names = sorted(path.name for path in self.out_dir.iterdir())
        self.assertEqual(
            names,
            [
                "CHANGELOG-v0.2.0.md",
                "SHA256SUMS",
                "institution-registry-v0.2.0.spec.json",
                "institution-registry-v0.2.0.wasm",
                "tuition-escrow-v0.2.0.spec.json",
                "tuition-escrow-v0.2.0.wasm",
            ],
        )

    def test_spec_json_is_pretty_printed_and_complete(self):
        self.package()
        spec_path = self.out_dir / "tuition-escrow-v0.2.0.spec.json"
        spec = json.loads(spec_path.read_text(encoding="utf-8"))
        self.assertEqual(len(spec), 1)
        self.assertIn("\n  ", spec_path.read_text(encoding="utf-8"))

    def test_checksums_match_the_assets(self):
        self.package("--changelog", str(self.changelog))
        lines = (self.out_dir / "SHA256SUMS").read_text(encoding="utf-8").splitlines()
        self.assertEqual(len(lines), 5)
        for line in lines:
            digest, name = line.split("  ", 1)
            actual = hashlib.sha256((self.out_dir / name).read_bytes()).hexdigest()
            self.assertEqual(digest, actual, name)

    def test_rejects_a_missing_wasm(self):
        (self.wasm_dir / "tuition_escrow.wasm").unlink()
        result = self.package()
        self.assertEqual(result.returncode, 1)
        self.assertIn("run `stellar contract build` first", result.stderr)

    def test_rejects_a_file_that_is_not_wasm(self):
        (self.wasm_dir / "tuition_escrow.wasm").write_bytes(b"not wasm")
        result = self.package()
        self.assertEqual(result.returncode, 1)
        self.assertIn("not a WebAssembly module", result.stderr)

    def test_rejects_an_empty_spec(self):
        (self.spec_dir / "tuition_escrow.spec.json").write_text("[]", encoding="utf-8")
        result = self.package()
        self.assertEqual(result.returncode, 1)
        self.assertIn("no contract spec entries", result.stderr)

    def test_rejects_an_invalid_tag(self):
        result = subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "package",
                "--tag",
                "0.2.0",
                "--wasm-dir",
                str(self.wasm_dir),
                "--spec-dir",
                str(self.spec_dir),
                "--out-dir",
                str(self.out_dir),
            ],
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("is not vMAJOR.MINOR.PATCH", result.stderr)


if __name__ == "__main__":
    unittest.main()
