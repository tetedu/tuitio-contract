# Contract invariants

The properties the contracts must never violate, written down in a form a tool
can read. This is preparation for formal verification, not verification: every
invariant here is a reviewed statement about the code and its tests, and none of
them has been proved.

Two artefacts:

| File | Role |
| --- | --- |
| [`spec/invariants.toml`](https://github.com/tetedu/tuitio-contract/blob/main/spec/invariants.toml) | Machine-readable source of truth: one `[[invariant]]` table per property |
| `INVARIANT[INV-…]` comments in `contracts/*/src/` | Enforcement points: the line that makes the property hold |

`scripts/check_invariants.py` keeps the two in step, and stops CI when they
drift apart.

## What is covered

| ID | Contract | Kind | Severity | Property |
| --- | --- | --- | --- | --- |
| `INV-ESC-001` | tuition-escrow | balance_conservation | critical | Escrowed tokens cover every outstanding obligation |
| `INV-ESC-002` | tuition-escrow | balance_conservation | high | `locked_amount` reports exactly the remaining obligation |
| `INV-ESC-003` | tuition-escrow | state_machine | critical | Term status follows one state machine and never goes backwards |
| `INV-ESC-004` | tuition-escrow | state_machine | critical | Terms settle strictly in order |
| `INV-ESC-005` | tuition-escrow | authorization | critical | Privileged operations require the exact named signature |
| `INV-ESC-006` | tuition-escrow | integrity | critical | Funds only ever reach the sponsor or the registered payout address |
| `INV-ESC-007` | tuition-escrow | integrity | high | Registry verification gates both grant creation and payout |
| `INV-ESC-008` | tuition-escrow | state_machine | high | The dispute window is non-zero and opens exactly once per attestation |
| `INV-ESC-009` | tuition-escrow | integrity | medium | Grant ids are unique and never reused |
| `INV-ESC-010` | tuition-escrow | arithmetic | high | Amount arithmetic is checked and rejects overflow |
| `INV-ESC-011` | tuition-escrow | state_machine | high | Cancellation cannot interrupt a live claim and refunds the remainder |
| `INV-ESC-012` | tuition-escrow | batching | medium | Batch settlement is bounded and its view predicts its behaviour |
| `INV-REG-001` | institution-registry | authorization | critical | Administration is single-holder and moves only by acceptance |
| `INV-REG-002` | institution-registry | state_machine | critical | Institution status follows the verification state machine |
| `INV-REG-003` | institution-registry | integrity | critical | Only a verified institution resolves a payout address |
| `INV-REG-004` | institution-registry | integrity | high | One record per address, with an append-only registration index |
| `INV-REG-005` | institution-registry | authorization | critical | Each registry operation is authorised by its designated signer |
| `INV-REG-006` | institution-registry | integrity | medium | Registration metadata is validated before it is stored |

## Format

Each `[[invariant]]` table carries these fields. The checker rejects a table
that is missing one, or that adds a field it does not know about.

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | `INV-<contract>-<NNN>`, where the contract part is `ESC` or `REG` |
| `title` | string | One line, the property in words |
| `kind` | enum | `balance_conservation`, `state_machine`, `authorization`, `arithmetic`, `integrity`, `batching` |
| `severity` | enum | `critical`, `high`, `medium` — what breaks if it is violated |
| `status` | enum | `documented` only. See [Status is honest](#status-is-honest) |
| `contract` | enum | `tuition-escrow` or `institution-registry` |
| `statement` | string | The property, precisely enough to become a proof obligation |
| `preconditions` | list | What must be true before the entry point runs |
| `postconditions` | list | What the entry point guarantees afterwards |
| `enforcement` | list | `function` — the code that makes the property hold |
| `functions` | list | Entry points and helpers the invariant constrains; checked against the source |
| `state` | list | Storage keys, struct fields and enums the invariant constrains |
| `related_tests` | list | Tests that exercise the property; checked against the source |
| `verification` | string | The harness that would discharge this property later |

### IDs

`INV-ESC-NNN` belongs to `contracts/tuition-escrow`, `INV-REG-NNN` to
`contracts/institution-registry`. Numbers are never reused: retire an invariant
by deleting its table and its markers rather than reassigning the number.

### Source markers

Every invariant appears at least once in the contract source, on the line that
enforces it:

```rust
// INVARIANT[INV-ESC-004]: terms settle strictly in order, so only the
// current term can be attested.
if term_index != grant.next_term {
    return Err(EscrowError::OutOfOrderTerm);
}
```

The marker is a comment: it changes no behaviour and adds no runtime cost.

### Status is honest

`status` is an enum with exactly one legal value today, `documented`. The
checker rejects `proven`, because no proof artefact exists in this repository.
When a harness lands, the value and its artefact are added together, in one
reviewable change.

## Running the check

```bash
python3 scripts/check_invariants.py
```

It fails with a list of problems when:

- a table is missing a field, or uses a value outside the documented enums;
- an id is malformed, duplicated, or belongs to the other contract;
- a function or test named in the spec does not exist in that contract;
- an invariant has no `INVARIANT[...]` marker in its contract's source;
- a marker names an invariant the spec does not define;
- an invariant is missing from this page.

It does not check whether the statement is true. Tests do that today; proof
tooling will do it later.

CI runs it in the `Invariants and release tooling` job.

## Adding or changing an invariant

1. Change the behaviour first, with a test that would fail without it.
2. Add or edit the `[[invariant]]` table, naming the functions and tests you
   touched.
3. Add an `INVARIANT[...]` marker at the enforcement point.
4. Add a row to the table above.
5. Run `python3 scripts/check_invariants.py`.

An invariant that no longer matches the code is worse than no invariant: it
teaches reviewers to trust a stale document. If behaviour must change and the
property cannot hold, say so in the change instead of quietly editing the
statement.

## Intended verification workflow

Soroban tooling for formal verification is still maturing, so this repository
records the obligations rather than discharging them. When tooling is usable,
each table becomes one harness, roughly:

| Kind | Candidate technique | What the harness does |
| --- | --- | --- |
| `balance_conservation`, `arithmetic` | Bounded model checking (Kani) over native Rust | Symbolic amounts, assert the token balance delta equals the `locked_amount` delta and that overflow is rejected |
| `state_machine`, `batching` | Bounded model checking, or exhaustive transition enumeration | Symbolic starting status and index, assert the call either errors without writing or takes a listed transition |
| `authorization` | Harness with an unauthorised caller in the auth context | Assert the call traps and storage is unchanged |
| `integrity` | Cross-contract harness with a registry double | Assert payees, ids and metadata satisfy the statement |

The workflow then is:

1. Write the harness next to the contract, referencing the invariant id.
2. Run it in CI as a separate job; it is allowed to be slow.
3. Only once it passes on every path the tool explores, change `status` and add
   the artefact path in the same pull request.
4. If a harness finds a counterexample, the invariant is wrong or the contract
   is: fix the code, add the failing case as a unit test, and record the find.

Until step 3 happens for an invariant, treat it as documentation of intent with
test coverage behind it — not as a guarantee.
