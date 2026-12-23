#!/usr/bin/env python3
"""Check the invariant spec against the contracts, the tests and the docs.

`spec/invariants.toml` describes the properties every reachable contract state
must satisfy. This script keeps it honest:

  * every invariant parses and carries the documented fields with allowed values
  * every function and test it names actually exists in that contract
  * every invariant is referenced by an `INVARIANT[ID]` marker in that
    contract's source, and every marker refers to a real invariant
  * every invariant is listed in docs/pages/invariants.md

Run it with `python3 scripts/check_invariants.py`. It has no dependencies
outside the standard library, and it never proves anything: it reports whether
the documentation still describes the code.

What it cannot check is whether the statement itself is true. That is what
tests and, eventually, verification tooling are for.
"""

from __future__ import annotations

import argparse
import re
import sys
import tomllib
from pathlib import Path

CONTRACTS = {
    "tuition-escrow": Path("contracts/tuition-escrow/src"),
    "institution-registry": Path("contracts/institution-registry/src"),
}

#: Contract name -> invariant id prefix.
ID_PREFIX = {"tuition-escrow": "INV-ESC", "institution-registry": "INV-REG"}

KINDS = {
    "balance_conservation",
    "state_machine",
    "authorization",
    "arithmetic",
    "integrity",
    "batching",
}
SEVERITIES = {"critical", "high", "medium"}
#: Deliberately narrow. Until verification tooling runs in CI, an invariant is
#: a reviewed property statement, never a proof.
STATUSES = {"documented"}

ID_RE = re.compile(r"^INV-[A-Z]{3}-\d{3}$")
MARKER_RE = re.compile(r"INVARIANT\[(?P<id>INV-[A-Z]{3}-\d{3})\]")

TEXT_FIELDS = ("title", "kind", "severity", "status", "contract", "statement", "verification")
LIST_FIELDS = ("preconditions", "postconditions", "enforcement", "functions", "state", "related_tests")
ALL_FIELDS = {"id", *TEXT_FIELDS, *LIST_FIELDS}


class Report:
    def __init__(self) -> None:
        self.errors: list[str] = []

    def error(self, message: str) -> None:
        self.errors.append(message)

    @property
    def ok(self) -> bool:
        return not self.errors


def load_spec(path: Path, report: Report) -> dict:
    if not path.is_file():
        report.error(f"{path} not found")
        return {}
    try:
        data = tomllib.loads(path.read_text(encoding="utf-8"))
    except tomllib.TOMLDecodeError as error:
        report.error(f"{path} is not valid TOML: {error}")
        return {}
    if str(data.get("schema_version")) != "1":
        report.error(f"{path}: unsupported schema_version {data.get('schema_version')!r}")
    invariants = data.get("invariant")
    if not isinstance(invariants, list) or not invariants:
        report.error(f"{path}: no [[invariant]] entries")
        return {}
    return data


def source_files(contract: str, root: Path) -> list[Path]:
    directory = root / CONTRACTS[contract]
    return sorted(directory.rglob("*.rs"))


def validate_shape(invariant: dict, index: int, report: Report) -> None:
    identifier = invariant.get("id", f"<entry {index}>")
    missing = ALL_FIELDS - set(invariant)
    if missing:
        report.error(f"{identifier}: missing fields {sorted(missing)}")
    unknown = set(invariant) - ALL_FIELDS
    if unknown:
        report.error(f"{identifier}: unknown fields {sorted(unknown)}")

    for field in TEXT_FIELDS:
        value = invariant.get(field)
        if not isinstance(value, str) or not value.strip():
            report.error(f"{identifier}: {field} must be a non-empty string")

    for field in LIST_FIELDS:
        value = invariant.get(field)
        if not isinstance(value, list) or not value:
            report.error(f"{identifier}: {field} must be a non-empty list")
            continue
        if any(not isinstance(item, str) or not item.strip() for item in value):
            report.error(f"{identifier}: {field} must contain non-empty strings")

    kind = invariant.get("kind")
    if kind is not None and kind not in KINDS:
        report.error(f"{identifier}: kind {kind!r} not in {sorted(KINDS)}")
    severity = invariant.get("severity")
    if severity is not None and severity not in SEVERITIES:
        report.error(f"{identifier}: severity {severity!r} not in {sorted(SEVERITIES)}")
    status = invariant.get("status")
    if status is not None and status not in STATUSES:
        report.error(
            f"{identifier}: status {status!r} not in {sorted(STATUSES)}; "
            "statuses beyond 'documented' need a verification artifact in the repo"
        )
    contract = invariant.get("contract")
    if contract is not None and contract not in CONTRACTS:
        report.error(f"{identifier}: contract {contract!r} not in {sorted(CONTRACTS)}")


def check_source_links(invariant: dict, root: Path, report: Report) -> set[str]:
    identifier = invariant.get("id")
    contract = invariant.get("contract")
    if contract not in CONTRACTS or not identifier:
        return set()

    expected_prefix = ID_PREFIX[contract]
    if not str(identifier).startswith(expected_prefix + "-"):
        report.error(
            f"{identifier}: contract {contract} expects ids starting {expected_prefix}-"
        )

    files = source_files(contract, root)
    if not files:
        report.error(f"{contract}: no source files under {CONTRACTS[contract]}")
        return set()

    everything = "\n".join(path.read_text(encoding="utf-8") for path in files)
    for name in invariant.get("functions", []):
        if not re.search(rf"\bfn {re.escape(name)}\s*\(", everything):
            report.error(f"{identifier}: function {name!r} not found in {contract}")

    test_sources = "\n".join(
        path.read_text(encoding="utf-8") for path in files if "test" in path.name
    )
    for name in invariant.get("related_tests", []):
        if not re.search(rf"\bfn {re.escape(name)}\s*\(", test_sources):
            report.error(f"{identifier}: test {name!r} not found in {contract} test modules")

    found = {match["id"] for match in MARKER_RE.finditer(everything)}
    if identifier not in found:
        report.error(f"{identifier}: no INVARIANT[{identifier}] marker in {contract} source")
    return found


def check_markers(invariants: list[dict], root: Path, report: Report) -> None:
    known = {invariant.get("id") for invariant in invariants}
    for contract in CONTRACTS:
        files = source_files(contract, root)
        markers: dict[str, list[str]] = {}
        for path in files:
            for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
                for match in MARKER_RE.finditer(line):
                    markers.setdefault(match["id"], []).append(f"{path}:{number}")
        for identifier, locations in markers.items():
            if identifier not in known:
                report.error(f"{locations[0]}: marker {identifier} has no spec entry")
            elif not identifier.startswith(ID_PREFIX[contract] + "-"):
                report.error(
                    f"{locations[0]}: marker {identifier} belongs to another contract"
                )


def check_docs(invariants: list[dict], docs: Path, report: Report) -> None:
    if not docs.is_file():
        report.error(f"{docs} not found")
        return
    text = docs.read_text(encoding="utf-8")
    for invariant in invariants:
        identifier = invariant.get("id")
        if identifier and identifier not in text:
            report.error(f"{identifier}: not listed in {docs}")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", default=str(Path(__file__).resolve().parent.parent))
    parser.add_argument("--spec", default="spec/invariants.toml")
    parser.add_argument("--docs", default="docs/pages/invariants.md")
    parser.add_argument("--quiet", action="store_true", help="only print failures")
    args = parser.parse_args(argv)

    root = Path(args.root).resolve()
    report = Report()
    data = load_spec(root / args.spec, report)
    invariants = data.get("invariant", []) if isinstance(data, dict) else []

    seen: set[str] = set()
    for index, invariant in enumerate(invariants):
        if not isinstance(invariant, dict):
            report.error(f"entry {index} is not a table")
            continue
        validate_shape(invariant, index, report)
        identifier = invariant.get("id")
        if isinstance(identifier, str):
            if not ID_RE.match(identifier):
                report.error(f"{identifier}: id must look like INV-ESC-001")
            if identifier in seen:
                report.error(f"{identifier}: duplicate id")
            seen.add(identifier)
        check_source_links(invariant, root, report)

    check_markers(invariants, root, report)
    check_docs(invariants, root / args.docs, report)

    if not report.ok:
        print("invariant spec check failed:", file=sys.stderr)
        for message in report.errors:
            print(f"  - {message}", file=sys.stderr)
        return 1

    if not args.quiet:
        print(f"checked {len(invariants)} invariants")
        for contract in CONTRACTS:
            ids = [i["id"] for i in invariants if i.get("contract") == contract]
            print(f"  {contract}: {len(ids)} invariants ({', '.join(ids)})")
        print("all invariants are referenced in source and listed in the docs")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
