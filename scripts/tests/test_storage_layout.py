from __future__ import annotations

import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import storage_layout


class StorageLayoutTests(unittest.TestCase):
    def test_committed_snapshot_matches_contract_types(self) -> None:
        snapshot = json.loads(storage_layout.SNAPSHOT.read_text(encoding="utf-8"))
        self.assertEqual(storage_layout.generate_snapshot(), snapshot)

    def test_additive_keys_are_compatible(self) -> None:
        previous = {
            "contracts": {
                "escrow": {
                    "keys": [{"variant": "Config", "value_type": "Config"}],
                    "types": {
                        "DataKey": {
                            "kind": "enum",
                            "variants": [{"name": "Config", "fields": []}],
                        }
                    },
                }
            }
        }
        current = {
            "contracts": {
                "escrow": {
                    "keys": previous["contracts"]["escrow"]["keys"]
                    + [{"variant": "NewKey", "value_type": "u32"}],
                    "types": {
                        "DataKey": {
                            "kind": "enum",
                            "variants": [
                                {"name": "Config", "fields": []},
                                {"name": "NewKey", "fields": ["Address"]},
                            ],
                        }
                    },
                }
            }
        }
        self.assertEqual(storage_layout.breaking_changes(previous, current), [])

    def test_removed_keys_and_changed_stored_types_are_breaking(self) -> None:
        previous = {
            "contracts": {
                "escrow": {
                    "keys": [{"variant": "Config", "value_type": "Config"}],
                    "types": {"Config": {"kind": "struct", "fields": []}},
                }
            }
        }
        current = {
            "contracts": {
                "escrow": {
                    "keys": [],
                    "types": {"Config": {"kind": "struct", "fields": ["new_field"]}},
                }
            }
        }
        changes = storage_layout.breaking_changes(previous, current)
        self.assertIn("escrow.Config: storage key removed", changes)
        self.assertIn("escrow.Config: stored type definition changed", changes)


if __name__ == "__main__":
    unittest.main()
