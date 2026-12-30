#!/usr/bin/env python3
"""Generate and check the Soroban contract storage-layout snapshot."""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
SNAPSHOT = ROOT / "config" / "storage-layout.json"
ACKNOWLEDGED = ROOT / "config" / "storage-layout-acknowledged.json"
CONTRACTS = {
    "institution_registry": {
        "source": ROOT / "contracts" / "institution-registry" / "src" / "types.rs",
        "keys": {
            "Admin": ("instance", "Address"),
            "PendingAdmin": ("instance", "Address"),
            "Institution": ("persistent", "Institution"),
            "Count": ("instance", "u32"),
            "InstitutionAt": ("persistent", "Address"),
            "Version": ("instance", "String"),
            "Cooldown": ("instance", "u64"),
            "ReregisterAfter": ("persistent", "u64"),
            "VerifiedCount": ("instance", "u32"),
            "PendingUpgrade": ("instance", "PendingUpgrade"),
            "PendingOperator": ("persistent", "Address"),
            "Escrow": ("instance", "Address"),
            "Reputation": ("persistent", "InstitutionReputation"),
        },
    },
    "tuition_escrow": {
        "source": ROOT / "contracts" / "tuition-escrow" / "src" / "types.rs",
        "keys": {
            "Config": ("instance", "Config"),
            "NextGrantId": ("instance", "u64"),
            "GrantRateLimitConfig": ("instance", "GrantRateLimitConfig"),
            "SponsorGrantRateLimit": ("persistent", "SponsorGrantRateLimit"),
            "Grant": ("persistent", "Grant"),
            "Term": ("persistent", "Term"),
            "BeneficiaryGrants": ("persistent", "Vec<u64>"),
            "Version": ("instance", "String"),
            "PendingAdmin": ("instance", "Address"),
            "PendingUpgrade": ("instance", "PendingUpgrade"),
            "Paused": ("instance", "bool"),
            "ReentrancyGuard": ("temporary", "bool"),
            "NextAmendmentId": ("instance", "u64"),
            "NextTemplateId": ("instance", "u64"),
            "ActiveAmendment": ("instance", "u64"),
            "AllowedToken": ("persistent", "bool"),
            "MultiToken": ("persistent", "bool"),
            "Claimed": ("persistent", "i128"),
            "TermAsset": ("persistent", "(Address, i128)"),
            "TermStates": ("persistent", "Vec<u32>"),
            "TermRecords": ("persistent", "Vec<TermRecord>"),
            "Template": ("persistent", "(i128, u32)"),
            "Schedule": ("persistent", "Vec<u64>"),
            "Attester": ("persistent", "Address"),
            "Dispute": ("persistent", "Dispute"),
            "DisputeTierConfig": ("persistent", "DisputeTierConfig"),
            "GrantSettings": ("persistent", "GrantSettings"),
            "Amendment": ("persistent", "Amendment"),
            "Analytics": ("persistent", "Analytics"),
            "ArchivedGrant": ("persistent", "ArchivedGrant"),
            "Recovery": ("persistent", "RecoveryProposal"),
            "SponsorPortfolio": ("persistent", "SponsorPortfolio"),
            "SponsorGrants": ("persistent", "Vec<u64>"),
            "SponsorGrantAt": ("persistent", "u64"),
            "SponsorGrantCount": ("persistent", "u32"),
            "InstitutionGrants": ("persistent", "Vec<u64>"),
        },
    },
}
TYPE_RE = re.compile(
    r"#\[contracttype\]\s*#\[derive\([^\]]+\)\]\s*pub\s+"
    r"(struct|enum)\s+([A-Za-z_]\w*)\s*\{(.*?)^\}",
    re.MULTILINE | re.DOTALL,
)


class LayoutError(Exception):
    """Raised when source, snapshots, or compatibility checks are invalid."""


def _type_definitions(source: str, contract: str) -> dict[str, dict[str, Any]]:
    definitions: dict[str, dict[str, Any]] = {}
    for match in TYPE_RE.finditer(source):
        kind, name, body = match.groups()
        if name in definitions:
            raise LayoutError(f"{contract}: duplicate contract type {name}")
        if kind == "struct":
            fields = re.findall(
                r"^\s*pub\s+([A-Za-z_]\w*)\s*:\s*([^,\n]+),?\s*$",
                body,
                re.MULTILINE,
            )
            if not fields:
                raise LayoutError(f"{contract}.{name}: no supported struct fields")
            definitions[name] = {
                "kind": "struct",
                "fields": [{"name": field, "type": type_.strip()} for field, type_ in fields],
            }
        else:
            variants = re.findall(
                r"^\s*([A-Za-z_]\w*)(?:\s*\(([^)]*)\))?"
                r"(?:\s*=\s*(\d+))?\s*,?\s*$",
                body,
                re.MULTILINE,
            )
            if not variants:
                raise LayoutError(f"{contract}.{name}: no supported enum variants")
            definitions[name] = {
                "kind": "enum",
                "variants": [
                    {
                        "name": variant,
                        "fields": [part.strip() for part in fields.split(",") if part.strip()],
                        "discriminant": int(value) if value else None,
                    }
                    for variant, fields, value in variants
                ],
            }

    if not definitions:
        raise LayoutError(f"{contract}: no #[contracttype] definitions found")
    return definitions



# Keys the contract no longer declares, kept so a base revision that still has
# them can be read. Their removal must also be acknowledged in
# config/storage-layout-acknowledged.json.
RETIRED_KEYS: dict[str, dict[str, tuple[str, str]]] = {
    "tuition_escrow": {
        "MultiSigConfig": ("persistent", "MultiSigConfig"),
        "Proposal": ("persistent", "MultiSigProposal"),
        "NextProposalId": ("instance", "u64"),
    },
}

def _storage_keys(
    source: str,
    contract: str,
    definitions: dict[str, dict[str, Any]],
    allow_stale_mapping: bool = False,
) -> list[dict[str, Any]]:
    data_key = definitions.get("DataKey")
    if data_key is None or data_key["kind"] != "enum":
        raise LayoutError(f"{contract}: DataKey must be a #[contracttype] enum")

    enum_match = re.search(
        r"#\[contracttype\]\s*#\[derive\([^\]]+\)\]\s*pub\s+enum\s+DataKey\s*\{(.*?)^\}",
        source,
        re.MULTILINE | re.DOTALL,
    )
    if enum_match is None:
        raise LayoutError(f"{contract}: cannot parse DataKey")
    variants = re.findall(
        r"^\s*([A-Za-z_]\w*)(?:\s*\(([^)]*)\))?\s*,?\s*(?://.*)?$",
        enum_match.group(1),
        re.MULTILINE,
    )
    if len(variants) != len(data_key["variants"]):
        raise LayoutError(f"{contract}: unsupported DataKey syntax")

    expected = dict(CONTRACTS[contract]["keys"])
    if allow_stale_mapping:
        # A historical revision may still declare keys the contract has since
        # retired. Map them so the comparison can report their removal.
        expected = {**RETIRED_KEYS.get(contract, {}), **expected}
    source_names = {name for name, _ in variants}
    unmapped = source_names - expected.keys()
    stale = expected.keys() - source_names
    if unmapped or (stale and not allow_stale_mapping):
        raise LayoutError(
            f"{contract}: storage-key mapping mismatch; "
            f"unmapped={sorted(unmapped)}, stale={sorted(stale)}"
        )

    keys = []
    for name, arguments in variants:
        storage, value_type = expected[name]
        args = [part.strip() for part in arguments.split(",") if part.strip()]
        if value_type not in definitions and value_type not in {
            "Address",
            "String",
            "bool",
            "i128",
            "u32",
            "u64",
            "Vec<u32>",
            "Vec<u64>",
            "Vec<TermRecord>",
            "(Address, i128)",
            "(i128, u32)",
        }:
            # A historical revision predates types the current mapping names.
            # That is the same situation allow_stale_mapping covers for keys:
            # the revision is read to compare against, not to validate. Record
            # it as unresolved rather than under the current name, so a value
            # type that genuinely changed still reads as a difference instead
            # of being silently equated with the name it has today.
            if not allow_stale_mapping:
                raise LayoutError(
                    f"{contract}.{name}: unknown stored value type {value_type}"
                )
            value_type = f"<absent at this revision: {value_type}>"
        keys.append(
            {
                "variant": name,
                "key_types": args,
                "storage": storage,
                "value_type": value_type,
            }
        )
    return keys


def generate_snapshot(
    source_contents: dict[str, str] | None = None,
    allow_stale_mapping: bool = False,
) -> dict[str, Any]:
    result: dict[str, Any] = {"schema_version": 1, "contracts": {}}
    for name, configuration in CONTRACTS.items():
        source = (
            source_contents[name]
            if source_contents is not None
            else configuration["source"].read_text(encoding="utf-8")
        )
        types = _type_definitions(source, name)
        result["contracts"][name] = {
            "keys": _storage_keys(source, name, types, allow_stale_mapping),
            "types": types,
        }
    return result


def breaking_changes(previous: dict[str, Any], current: dict[str, Any]) -> list[str]:
    changes = []
    old_contracts = previous.get("contracts", {})
    new_contracts = current.get("contracts", {})
    for contract, old_schema in old_contracts.items():
        new_schema = new_contracts.get(contract)
        if new_schema is None:
            changes.append(f"{contract}: contract removed")
            continue

        old_keys = {key["variant"]: key for key in old_schema.get("keys", [])}
        new_keys = {key["variant"]: key for key in new_schema.get("keys", [])}
        for name, old_key in old_keys.items():
            if name not in new_keys:
                changes.append(f"{contract}.{name}: storage key removed")
            elif new_keys[name] != old_key:
                changes.append(f"{contract}.{name}: key or stored value type changed")

        old_types = old_schema.get("types", {})
        new_types = new_schema.get("types", {})
        for name, old_type in old_types.items():
            new_type = new_types.get(name)
            if new_type is None:
                changes.append(f"{contract}.{name}: stored type removed")
            elif name == "DataKey" and old_type.get("kind") == "enum":
                new_variants = {
                    variant["name"]: variant for variant in new_type.get("variants", [])
                }
                for variant in old_type.get("variants", []):
                    if new_variants.get(variant["name"]) != variant:
                        changes.append(
                            f"{contract}.DataKey.{variant['name']}: key variant changed"
                        )
            elif new_type != old_type:
                changes.append(f"{contract}.{name}: stored type definition changed")
    return changes


def _read_base_snapshot(ref: str) -> dict[str, Any]:
    """The base revision's storage layout, derived from its contract sources.

    The base's committed snapshot is not used as the baseline. A snapshot is
    only as current as the last person to regenerate it, and when one drifts
    the comparison stops describing the contracts and starts describing the
    drift: every change accumulated since then is reported against whoever
    regenerates it next. The sources are ground truth and cannot drift, so
    this reads those, and falls back to the committed snapshot only when the
    sources cannot be read at that revision.
    """
    sources = {}
    for name, configuration in CONTRACTS.items():
        path = configuration["source"].relative_to(ROOT).as_posix()
        try:
            sources[name] = subprocess.run(
                ["git", "show", f"{ref}:{path}"],
                cwd=ROOT,
                check=True,
                capture_output=True,
                text=True,
            ).stdout
        except subprocess.CalledProcessError:
            sources = None
            break
    if sources is not None:
        return generate_snapshot(sources, allow_stale_mapping=True)

    try:
        content = subprocess.run(
            ["git", "show", f"{ref}:config/storage-layout.json"],
            cwd=ROOT,
            check=True,
            capture_output=True,
            text=True,
        ).stdout
        return json.loads(content)
    except subprocess.CalledProcessError as exc:
        raise LayoutError(
            f"cannot load base contract types or snapshot at {ref}: {exc}"
        ) from exc
    except json.JSONDecodeError as exc:
        raise LayoutError(f"base storage snapshot at {ref} is invalid: {exc}") from exc


def _acknowledged_changes() -> dict[str, str]:
    """Layout changes a reviewer has accepted, as {"contract.item": reason}.

    The guard reports a breaking change for anything that makes data written
    under the old layout unreadable. Some of those are intended, and before
    this file there was no way to say so: the check could only be red or
    ignored, which is how it came to be ignored. An entry here is a written,
    reviewable statement that a specific change is deliberate -- it never
    silences a change nobody listed, and the reason travels with the diff.
    """
    if not ACKNOWLEDGED.exists():
        return {}
    data = json.loads(ACKNOWLEDGED.read_text(encoding="utf-8"))
    entries = data.get("acknowledged", {})
    if not isinstance(entries, dict):
        raise LayoutError(f"{ACKNOWLEDGED.name}: 'acknowledged' must be an object")
    for item, reason in entries.items():
        if not isinstance(reason, str) or not reason.strip():
            raise LayoutError(f"{ACKNOWLEDGED.name}: {item} needs a non-empty reason")
    return entries


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write", action="store_true", help="write the current snapshot")
    parser.add_argument("--check", action="store_true", help="check the committed snapshot")
    parser.add_argument(
        "--base-ref", help="fail if current storage layout breaks this Git snapshot"
    )
    args = parser.parse_args(argv)
    if args.write == args.check:
        parser.error("choose exactly one of --write or --check")

    try:
        current = generate_snapshot()
        if args.write:
            SNAPSHOT.write_text(
                json.dumps(current, indent=2, ensure_ascii=True) + "\n",
                encoding="utf-8",
            )
            print(f"Updated {SNAPSHOT.relative_to(ROOT)}")
            return 0

        committed = json.loads(SNAPSHOT.read_text(encoding="utf-8"))
        if committed != current:
            raise LayoutError(
                "storage snapshot is stale; run python3 scripts/storage_layout.py --write"
            )
        if args.base_ref:
            changes = breaking_changes(_read_base_snapshot(args.base_ref), current)
            acknowledged = _acknowledged_changes()
            unacknowledged = [
                change for change in changes if change.split(":", 1)[0] not in acknowledged
            ]
            if unacknowledged:
                raise LayoutError(
                    "breaking storage-layout changes detected:\n- "
                    + "\n- ".join(unacknowledged)
                    + "\n\nEach one makes data already written under the old layout "
                    + "unreadable. If a change is intended, record it in "
                    + f"{ACKNOWLEDGED.relative_to(ROOT).as_posix()} with the reason, "
                    + "and say in the pull request how deployed data is migrated."
                )
            for change in changes:
                print(f"acknowledged layout change: {change}")
        print("Storage layout matches the committed snapshot.")
        return 0
    except (LayoutError, OSError, json.JSONDecodeError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
