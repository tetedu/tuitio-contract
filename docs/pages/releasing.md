# Releasing

Releases are cut by pushing a version tag. The tag's commit is built, its
contracts are exported, and the result is published as a GitHub release with the
optimized WASM, the contract spec JSON and the changelog. Nothing is published
from a branch push.

## Versioning

Semantic versioning, `vMAJOR.MINOR.PATCH`, derived from the
[Conventional Commits](https://www.conventionalcommits.org/) since the previous
tag. Pull request titles are the commit subjects on `main` (the repository
squash-merges), so they must follow the convention already used in
[CONTRIBUTING.md](https://github.com/tetedu/tuitio-contract/blob/main/CONTRIBUTING.md).

| Commit since the last tag | Minimum bump |
| --- | --- |
| `feat!:` or a `BREAKING CHANGE:` / `BREAKING-CHANGE:` footer | MAJOR |
| `feat:` | MINOR |
| `fix:`, `perf:`, `revert:` | PATCH |
| `docs:`, `test:`, `ci:`, `build:`, `refactor:`, `chore:` | none |

The workflow enforces the convention rather than trusting it:

- a tag that bumps **less** than the commits demand fails before anything is
  built — a breaking change cannot ship as a patch release;
- bumping **further** than required is allowed, for a deliberate release
  boundary (a fix-only release cut as a minor, for example);
- the tag must equal `workspace.package.version` in
  [Cargo.toml](https://github.com/tetedu/tuitio-contract/blob/main/Cargo.toml),
  so artifacts never carry a version their manifest disagrees with;
- the tag must be newer than the previous release tag and must point at the
  commit that is being released.

## Cutting a release

1. In a PR, set `workspace.package.version` in `Cargo.toml` to the version you
   intend to tag, and let the PR title describe the change with a conventional
   prefix. Merge it once CI is green.
2. Tag that commit and push the tag:

   ```bash
   git checkout main && git pull
   git tag -a v0.2.0 -m "Tuitio contracts v0.2.0"
   git push origin v0.2.0
   ```

3. Watch the **Release** workflow. It validates the tag, runs the release
   tooling's tests, builds the contracts, extracts the specs, packages the
   assets, creates a draft release, uploads the assets, and only then publishes.
4. Check the release page: notes grouped by commit type, five assets plus
   `SHA256SUMS`, links to the compare view.

Tags created outside this process — on a feature branch, or without the manifest
bump — stop at the validation step with a message that says which rule failed.

## What the workflow does

`.github/workflows/release.yml`, triggered by `push` of a tag matching
`vMAJOR.MINOR.PATCH`:

| Step | What it does |
| --- | --- |
| Refuse an existing release | Queries the releases API for the tag; any existing release (including a leftover draft) aborts the run |
| Check out and fetch tags | Full history, so the changelog spans from the previous release |
| Verify the tag is on the default branch | `git merge-base --is-ancestor`, so a tag on an unmerged branch cannot publish |
| Test the release tooling | `python3 -m unittest discover -s scripts/release` |
| Validate the tag | `scripts/release/release.py plan` — bump rules, manifest equality, changelog and notes |
| Build | `stellar contract build` (release profile: `opt-level = "z"`, LTO, stripped) |
| Extract specs | `stellar contract info interface --wasm … --output json` per contract |
| Package | `scripts/release/release.py package` — versioned names, pretty-printed specs, `SHA256SUMS` |
| Draft then publish | `gh release create --draft`, upload assets, `gh release edit --draft=false --latest` |

`permissions: contents: write` is the entire permission set: no pull-request,
package or OIDC scope, and no personal access token. The workflow authenticates
with the `GITHUB_TOKEN` GitHub generates for the run.

## Release assets

| Asset | Contents |
| --- | --- |
| `institution-registry-vX.Y.Z.wasm` | Optimized registry contract |
| `tuition-escrow-vX.Y.Z.wasm` | Optimized escrow contract |
| `institution-registry-vX.Y.Z.spec.json` | Contract spec (`SCSpecEntry` list) as JSON |
| `tuition-escrow-vX.Y.Z.spec.json` | Contract spec (`SCSpecEntry` list) as JSON |
| `CHANGELOG-vX.Y.Z.md` | Changelog for this release |
| `SHA256SUMS` | SHA-256 of every asset, `sha256sum -c` format |

The spec JSON is what bindings generators consume, so a client can be built
against a released contract version without deploying it first:

```bash
stellar contract info interface --wasm tuition-escrow-v0.2.0.wasm --output json
sha256sum -c SHA256SUMS
```

Builds are reproducible from fixed inputs — the tag, the committed `Cargo.lock`,
the toolchain pinned in `rust-toolchain.toml`, and the `stellar` CLI version
pinned in the workflow. `SHA256SUMS` is there so you can check a download rather
than trust it.

## Safety behaviour

- **No duplicate releases.** The first step queries the releases API; a second
  run for the same tag fails instead of overwriting. If an earlier run died
  after creating the draft, inspect and delete that draft deliberately, then
  re-run.
- **No half-published release.** Assets are uploaded to a draft; publication is
  a separate step. A failure while uploading leaves an unpublished draft, never
  a release that is missing artifacts.
- **Nothing to undo for validation failures.** The tag and manifest checks run
  before the build, so a mistyped tag costs a failed workflow run, not a
  release.
- **A tag is not deleted by the workflow.** If a release must be withdrawn,
  delete the release and the tag by hand and say so in the repository.

## Required repository configuration

No secrets are needed. Two settings are worth confirming once, in
**Settings → Actions → General** and **Settings → Rules**:

1. **Workflow permissions** must allow write access, otherwise the token cannot
   create the release even though the workflow requests `contents: write`. Under
   *Workflow permissions*, choose *Read and write permissions*. (Organizations
   can force this repository-wide; if the org policy is read-only, the job fails
   at the release step with a 403 and the fix is at the org level, not in this
   file.)
2. **Tag protection** for the release tags, so only maintainers can create
   `v*` tags: a ruleset targeting `refs/tags/v*` with *Restrict creations*
   enabled. Without it, anyone with write access can start a release.

Branch protection on `main` should require the CI checks, as it already does for
the merge workflow.

## Local dry run

The workflow publishes, so test the parts locally instead of pushing a tag:

```bash
# 1. Version rules and changelog, against the current history
python3 scripts/release/release.py plan --tag v0.2.0 \
  --notes-file build/RELEASE_NOTES.md --changelog build/CHANGELOG.md

# 2. Tests for the tooling itself
python3 -m unittest discover -s scripts/release -p 'test_*.py'

# 3. Build, export and package exactly as the workflow does
stellar contract build
mkdir -p build/spec
for crate in institution_registry tuition_escrow; do
  stellar contract info interface --wasm "target/wasm32v1-none/release/$crate.wasm" \
    --output json > "build/spec/$crate.spec.json"
done
python3 scripts/release/release.py package --tag v0.2.0 \
  --wasm-dir target/wasm32v1-none/release --spec-dir build/spec --out-dir dist \
  --changelog build/CHANGELOG.md
ls dist
```

`plan` works on the checked-out commit, so it can be rehearsed before the tag
exists; when the tag ref is present locally it must point at that commit. The
rejection paths are covered by `scripts/release/test_release.py`, which drives
real git repositories through each rule.

## Why a script and not a Node tool

`semantic-release` and `release-please` are good tools, but both bring a Node
toolchain and a plugin tree into a repository that has none, and neither knows
how to build Soroban artifacts. `scripts/release/release.py` is about 500 lines of
standard-library Python with 34 tests, covers the Conventional Commit analysis,
the changelog and the asset naming in one place, and runs identically in CI and
on a laptop. If the repository ever grows a JavaScript surface,
`semantic-release` becomes a reasonable replacement for the `plan` step alone —
the packaging step stays.
