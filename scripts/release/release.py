#!/usr/bin/env python3
"""Release tooling for the Tuitio Soroban contracts.

Driven by ``.github/workflows/release.yml``, which runs on a ``vX.Y.Z`` tag push:

  plan     validate the tag against Conventional Commit history, then write the
           changelog and the GitHub release notes
  package  turn the built WASM and contract specs into named release assets

The version of record is the git tag. ``plan`` refuses a tag that does not bump
at least as far as the commits demand (a breaking change shipped as a patch, for
example) and refuses a tag that disagrees with ``workspace.package.version`` in
``Cargo.toml``, so a published artifact can never carry the wrong version.

Standard library only. The repository has no Node or Python dependency tree, and
this tool is not worth introducing one for; see docs/pages/releasing.md.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import subprocess
import sys
import tomllib
from dataclasses import dataclass, field
from pathlib import Path

TAG_RE = re.compile(r"^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")
COMMIT_RE = re.compile(
    r"^(?P<type>[a-zA-Z]+)(?:\((?P<scope>[^()]*)\))?(?P<breaking>!)?:[ \t]*(?P<description>\S.*)$"
)
BREAKING_FOOTER_RE = re.compile(r"^BREAKING[ -]CHANGE:[ \t]*(?P<note>.*)$", re.MULTILINE)

#: Conventional Commit types that force a release, and the bump they force.
TYPE_BUMPS = {
    "feat": "minor",
    "fix": "patch",
    "perf": "patch",
    "revert": "patch",
}

BUMP_RANK = {"none": 0, "patch": 1, "minor": 2, "major": 3}

#: Contract crates to ship: (cargo name, asset name, description).
CONTRACTS = [
    ("institution_registry", "institution-registry", "institution verification registry"),
    ("tuition_escrow", "tuition-escrow", "tuition escrow and term settlement"),
]


class ReleaseError(Exception):
    """A condition that must stop the release before anything is published."""


@dataclass(frozen=True)
class Commit:
    sha: str
    subject: str
    body: str
    type: str
    scope: str | None
    description: str
    breaking: bool = False
    breaking_notes: tuple[str, ...] = ()


@dataclass
class Plan:
    tag: str
    version: str
    previous_tag: str | None
    actual_bump: str
    required_bump: str
    commits: list[Commit] = field(default_factory=list)


# ----- version helpers ------------------------------------------------------


def parse_tag(tag: str) -> tuple[int, int, int]:
    match = TAG_RE.match(tag)
    if not match:
        raise ReleaseError(
            f"tag {tag!r} is not vMAJOR.MINOR.PATCH "
            "(no leading zeroes, no pre-release suffix)"
        )
    major, minor, patch = (int(part) for part in match.groups())
    return major, minor, patch


def compare_tags(left: str, right: str) -> int:
    a, b = parse_tag(left), parse_tag(right)
    return (a > b) - (a < b)


def actual_bump(previous: str, current: str) -> str:
    old, new = parse_tag(previous), parse_tag(current)
    if new[0] != old[0]:
        return "major"
    if new[1] != old[1]:
        return "minor"
    if new[2] != old[2]:
        return "patch"
    return "none"


# ----- commit parsing -------------------------------------------------------


def parse_commit(sha: str, subject: str, body: str) -> Commit:
    match = COMMIT_RE.match(subject)
    notes = tuple(note.strip() for note in BREAKING_FOOTER_RE.findall(body) if note.strip())
    if not match:
        return Commit(
            sha=sha,
            subject=subject,
            body=body,
            type="other",
            scope=None,
            description=subject.strip(),
            breaking=bool(notes),
            breaking_notes=notes,
        )
    breaking = bool(match["breaking"]) or bool(notes)
    if breaking and not notes:
        notes = ("declared breaking in the subject",)
    return Commit(
        sha=sha,
        subject=subject,
        body=body,
        type=match["type"].lower(),
        scope=(match["scope"] or "").strip() or None,
        description=match["description"].strip(),
        breaking=breaking,
        breaking_notes=notes,
    )


def required_bump(commits: list[Commit]) -> str:
    """The smallest bump the commit history justifies."""
    if any(commit.breaking for commit in commits):
        return "major"
    levels = {TYPE_BUMPS.get(commit.type, "none") for commit in commits}
    return max(levels, key=BUMP_RANK.__getitem__) if levels else "none"


# ----- git helpers ----------------------------------------------------------


def git(*args: str) -> str:
    try:
        result = subprocess.run(
            ["git", *args],
            check=True,
            capture_output=True,
            text=True,
        )
    except FileNotFoundError as error:  # pragma: no cover - git is a hard requirement
        raise ReleaseError("git is not installed") from error
    except subprocess.CalledProcessError as error:
        raise ReleaseError(
            f"git {' '.join(args)} failed: {error.stderr.strip() or error.stdout.strip()}"
        ) from error
    return result.stdout


def git_ok(*args: str) -> bool:
    return subprocess.run(["git", *args], capture_output=True).returncode == 0


def previous_tag() -> str | None:
    """Highest release tag reachable from the parent of ``HEAD``."""
    if not git_ok("rev-parse", "--verify", "--quiet", "HEAD^"):
        return None
    listing = git("tag", "--list", "v*", "--merged", "HEAD^", "--sort=-v:refname")
    for candidate in listing.split():
        if TAG_RE.match(candidate):
            return candidate
    return None


def read_commits(previous: str | None) -> list[Commit]:
    revision_range = f"{previous}..HEAD" if previous else "HEAD"
    raw = git("log", "--no-merges", "--format=%H%x1f%s%x1f%b%x1e", revision_range)
    commits = []
    for record in raw.split("\x1e"):
        record = record.strip("\n")
        if not record:
            continue
        parts = record.split("\x1f")
        sha, subject, body = parts[0], parts[1], parts[2] if len(parts) > 2 else ""
        commits.append(parse_commit(sha, subject, body))
    return commits


def cargo_version(manifest: Path) -> str:
    if not manifest.is_file():
        raise ReleaseError(f"{manifest} not found; pass --cargo-manifest")
    data = tomllib.loads(manifest.read_text(encoding="utf-8"))
    package = data.get("workspace", {}).get("package") or data.get("package") or {}
    version = package.get("version")
    if not version:
        raise ReleaseError(f"{manifest} declares no package or workspace.package version")
    return str(version)


# ----- planning -------------------------------------------------------------


def build_plan(tag: str, manifest: Path) -> Plan:
    parse_tag(tag)
    version = tag[1:]

    declared = cargo_version(manifest)
    if declared != version:
        raise ReleaseError(
            f"tag {tag} disagrees with workspace.package.version {declared} in {manifest}; "
            "bump the manifest in a PR and tag that commit, rather than shipping "
            "artifacts whose version disagrees with their tag"
        )

    # The tag must name the commit that is checked out; anything else means the
    # ref moved under the workflow, or the tag was not created from this commit.
    if git_ok("rev-parse", "--verify", "--quiet", f"refs/tags/{tag}"):
        tagged = git("rev-list", "-n", "1", f"refs/tags/{tag}").strip()
        head = git("rev-list", "-n", "1", "HEAD").strip()
        if tagged != head:
            raise ReleaseError(
                f"tag {tag} points at {tagged[:7]}, but the checked out commit is {head[:7]}"
            )

    previous = previous_tag()
    if previous is None:
        bump = "initial"
    else:
        if compare_tags(previous, tag) >= 0:
            raise ReleaseError(f"tag {tag} is not newer than the previous release {previous}")
        bump = actual_bump(previous, tag)

    commits = read_commits(previous)
    required = required_bump(commits)
    if bump != "initial" and BUMP_RANK[bump] < BUMP_RANK[required]:
        raise ReleaseError(
            f"tag {tag} bumps {bump} from {previous}, but the commits since {previous} "
            f"require at least {required} ({_bump_reason(commits)}). "
            "Choose a tag that reflects the change, or split the release."
        )

    return Plan(
        tag=tag,
        version=version,
        previous_tag=previous,
        actual_bump=bump,
        required_bump=required,
        commits=commits,
    )


def _bump_reason(commits: list[Commit]) -> str:
    breaking = [commit for commit in commits if commit.breaking]
    if breaking:
        return f"breaking change in {breaking[0].sha[:7]}"
    feats = [commit for commit in commits if commit.type == "feat"]
    if feats:
        return f"feature in {feats[0].sha[:7]}"
    return "fixes"


# ----- rendering ------------------------------------------------------------

SECTIONS = [
    ("feat", "Features"),
    ("fix", "Bug fixes"),
    ("perf", "Performance"),
    ("revert", "Reverts"),
    ("refactor", "Refactoring"),
    ("docs", "Documentation"),
    ("test", "Tests"),
    ("ci", "CI"),
    ("build", "Build"),
    ("chore", "Maintenance"),
    ("other", "Other changes"),
]


def _summary(commit: Commit, repo_url: str | None) -> str:
    scope = f"**{commit.scope}:** " if commit.scope else ""
    line = f"- {scope}{commit.description}"
    if commit.breaking:
        line += " ⚠"
    reference = f"[{commit.sha[:7]}]({repo_url}/commit/{commit.sha})" if repo_url else commit.sha[:7]
    return f"{line} ({reference})"


def render_changelog(plan: Plan, repo_url: str | None = None) -> str:
    lines = [f"# {plan.version}", ""]
    if plan.previous_tag:
        subtitle = f"Changes since {plan.previous_tag}."
        if repo_url:
            subtitle += f" [Full diff]({repo_url}/compare/{plan.previous_tag}...{plan.tag})."
    else:
        subtitle = "First tagged release."
    lines.extend([subtitle, ""])

    body_start = len(lines)
    for kind, heading in SECTIONS:
        section = [commit for commit in plan.commits if commit.type == kind]
        if not section:
            continue
        lines.extend([f"### {heading}", ""])
        lines.extend(_summary(commit, repo_url) for commit in section)
        lines.append("")

    breaking = [commit for commit in plan.commits if commit.breaking]
    if breaking:
        lines.extend(["### Breaking changes", ""])
        for commit in breaking:
            note = "; ".join(commit.breaking_notes) or commit.description
            lines.append(f"- {note[0].upper()}{note[1:]}")
        lines.append("")

    if len(lines) == body_start:
        lines.extend(["No user-visible changes.", ""])
    return "\n".join(lines).rstrip() + "\n"


def render_notes(plan: Plan, artifacts: list[tuple[str, str]], repo_url: str | None) -> str:
    changelog_body = render_changelog(plan, repo_url).split("\n", 2)[2].lstrip("\n")
    lines = [f"## Tuitio contracts {plan.tag}", "", changelog_body.rstrip(), "", "## Assets", ""]
    lines.extend(["| Asset | Contents |", "| --- | --- |"])
    lines.extend(f"| `{name}` | {description} |" for name, description in artifacts)
    lines.extend(
        [
            "",
            "Every asset is named with its release version and `SHA256SUMS` covers",
            "all of them; verify a download with `sha256sum -c SHA256SUMS`.",
            "",
            "The WASM is built in release mode (`opt-level = z`, LTO, stripped) with",
            "the toolchain pinned in `rust-toolchain.toml` and the `stellar` CLI",
            "pinned in the workflow, so this tag rebuilds from fixed inputs.",
        ]
    )
    if repo_url and plan.previous_tag:
        lines.extend(["", f"**Full changelog**: {repo_url}/compare/{plan.previous_tag}...{plan.tag}"])
    return "\n".join(lines).rstrip() + "\n"


def planned_assets(tag: str) -> list[tuple[str, str]]:
    assets = [
        (f"{dashed}-{tag}.wasm", f"{description} (optimized WASM)")
        for _, dashed, description in CONTRACTS
    ]
    assets.extend(
        (f"{dashed}-{tag}.spec.json", f"{description} contract spec (JSON)")
        for _, dashed, description in CONTRACTS
    )
    assets.append((f"CHANGELOG-{tag}.md", "changelog for this release"))
    assets.append(("SHA256SUMS", "SHA-256 checksums of every asset"))
    return assets


# ----- packaging ------------------------------------------------------------


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def package_assets(
    tag: str,
    wasm_dir: Path,
    spec_dir: Path,
    out_dir: Path,
    changelog: Path | None,
) -> list[Path]:
    version = tag[1:]
    out_dir.mkdir(parents=True, exist_ok=True)
    written: list[Path] = []
    descriptions = {f"{dashed}-{tag}.wasm": f"{description} (optimized WASM)"
                    for _, dashed, description in CONTRACTS}
    descriptions.update({f"{dashed}-{tag}.spec.json": f"{description} contract spec (JSON)"
                         for _, dashed, description in CONTRACTS})

    for crate, dashed, _description in CONTRACTS:
        wasm_src = wasm_dir / f"{crate}.wasm"
        if not wasm_src.is_file():
            raise ReleaseError(f"missing {wasm_src}; run `stellar contract build` first")
        payload = wasm_src.read_bytes()
        if not payload.startswith(b"\0asm"):
            raise ReleaseError(f"{wasm_src} is not a WebAssembly module")
        wasm_dst = out_dir / f"{dashed}-{tag}.wasm"
        wasm_dst.write_bytes(payload)
        written.append(wasm_dst)

        spec_src = spec_dir / f"{crate}.spec.json"
        if not spec_src.is_file():
            raise ReleaseError(
                f"missing {spec_src}; extract it with `stellar contract info interface`"
            )
        spec = json.loads(spec_src.read_text(encoding="utf-8"))
        if not isinstance(spec, list) or not spec:
            raise ReleaseError(f"{spec_src} contains no contract spec entries")
        spec_dst = out_dir / f"{dashed}-{tag}.spec.json"
        spec_dst.write_text(json.dumps(spec, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        written.append(spec_dst)

    if changelog is not None:
        if not changelog.is_file():
            raise ReleaseError(f"{changelog} not found; run the plan step first")
        changelog_dst = out_dir / f"CHANGELOG-{tag}.md"
        changelog_dst.write_text(changelog.read_text(encoding="utf-8"), encoding="utf-8")
        written.append(changelog_dst)

    entries = sorted((_sha256(path), path.name) for path in written)
    (out_dir / "SHA256SUMS").write_text(
        "".join(f"{digest}  {name}\n" for digest, name in entries), encoding="utf-8"
    )
    for path in written:
        print(f"{path.name}\t{descriptions.get(path.name, 'changelog for this release')}")
    print(f"SHA256SUMS\t{len(entries)} assets, {version}")
    return written


# ----- CLI ------------------------------------------------------------------


def derive_repo_url() -> str | None:
    try:
        remote = git("remote", "get-url", "origin").strip()
    except ReleaseError:
        return None
    match = re.search(r"github\.com[:/](?P<slug>[^/]+/[^/.]+?)(?:\.git)?$", remote)
    return f"https://github.com/{match['slug']}" if match else None


def cmd_plan(args: argparse.Namespace) -> int:
    plan = build_plan(args.tag, Path(args.cargo_manifest))
    repo_url = args.repo_url or derive_repo_url()
    changelog = render_changelog(plan, repo_url)

    print(f"tag:            {plan.tag}")
    print(f"version:        {plan.version}")
    print(f"previous tag:   {plan.previous_tag or '(none, first release)'}")
    print(f"commits:        {len(plan.commits)}")
    print(f"required bump:  {plan.required_bump}")
    print(f"actual bump:    {plan.actual_bump}")

    if args.changelog:
        path = Path(args.changelog)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(changelog, encoding="utf-8")
        print(f"wrote {path}")
    if args.notes_file:
        path = Path(args.notes_file)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(render_notes(plan, planned_assets(plan.tag), repo_url), encoding="utf-8")
        print(f"wrote {path}")

    print()
    print(changelog, end="")
    return 0


def cmd_package(args: argparse.Namespace) -> int:
    parse_tag(args.tag)
    changelog = Path(args.changelog) if args.changelog else None
    package_assets(
        tag=args.tag,
        wasm_dir=Path(args.wasm_dir),
        spec_dir=Path(args.spec_dir),
        out_dir=Path(args.out_dir),
        changelog=changelog,
    )
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="command", required=True)

    plan = sub.add_parser("plan", help="validate the version tag and write release notes")
    plan.add_argument("--tag", required=True, help="version tag being released, e.g. v0.2.0")
    plan.add_argument("--notes-file", help="write GitHub release notes here")
    plan.add_argument("--changelog", help="write the markdown changelog here")
    plan.add_argument("--cargo-manifest", default="Cargo.toml")
    plan.add_argument("--repo-url", help="GitHub URL used for commit and compare links")
    plan.set_defaults(func=cmd_plan)

    package = sub.add_parser("package", help="name and checksum the release assets")
    package.add_argument("--tag", required=True)
    package.add_argument("--wasm-dir", required=True)
    package.add_argument("--spec-dir", required=True)
    package.add_argument("--out-dir", required=True)
    package.add_argument("--changelog")
    package.set_defaults(func=cmd_package)

    args = parser.parse_args(argv)
    try:
        return args.func(args)
    except ReleaseError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
