# Audit scope

## In scope

| File | Lines | Purpose |
|---|---:|---|
| `contracts/tuition-escrow/src/lib.rs` | ~860 | Grant lifecycle, fund custody, settlement |
| `contracts/tuition-escrow/src/types.rs` | ~100 | `Grant`, `Term`, `Config`, storage keys |
| `contracts/tuition-escrow/src/errors.rs` | ~50 | Error codes (public interface) |
| `contracts/tuition-escrow/src/events.rs` | ~130 | Events (public interface for the indexer) |
| `contracts/tuition-escrow/src/registry.rs` | ~16 | The registry interface as the escrow sees it |
| `contracts/institution-registry/src/lib.rs` | ~500 | Institution lifecycle, payout lookup, admin handover |
| `contracts/institution-registry/src/types.rs` | ~70 | `Institution`, statuses, storage keys, limits |
| `contracts/institution-registry/src/errors.rs` | ~30 | Error codes |
| `contracts/institution-registry/src/events.rs` | ~105 | Events |
| `scripts/deploy_testnet.sh` | ~85 | Ordered deploy and initialize |

About 1,900 lines of contract code, excluding tests. The tests (`test.rs`,
`property_test.rs`, about 2,500 lines) are not in scope for findings, but they
are the best map of intended behaviour.

## Out of scope

- `soroban-sdk` and the Soroban host itself (report upstream). We do **rely**
  on specific host behaviour, listed under
  [Host assumptions](#host-assumptions), and those assumptions are in scope.
- The token contract. In practice it is the Stellar Asset Contract (SAC),
  but the escrow accepts any SEP-41 token. See
  [known-limitations.md](known-limitations.md#l2-any-token-can-back-a-grant).
- tuitio-backend (indexer, API) and tuitio-frontend. They read events and
  call the contracts, but hold no keys that control funds.
- Compromise of keys held by deployers, admins or users.

## Actors and trust

| Actor | Identified by | Trusted for | Can do |
|---|---|---|---|
| **Registry admin** | `institution-registry` `Admin` key | Honest verification of institutions | `verify`, `suspend`, `set_cooldown`, `propose_admin`, `cancel_admin_proposal` |
| **Escrow admin** | `Config.admin` | Fair dispute resolution | `resolve_dispute`, nothing else |
| **Institution** | Its registered address (`Institution.admin`) | Honest attestation; controlling its payout key | `register`, `update_payout`, `deactivate`, `attest_term` on its own grants |
| **Sponsor** | `Grant.sponsor` | Nothing; it is the party being protected | `create_grant`, `create_scheduled_grant`, `dispute_term`, `cancel_grant` on its own grants |
| **Beneficiary** | `Grant.beneficiary` | Nothing | Nothing. Recorded for attribution only, never authorised, never paid |
| **Anyone / keeper** | Any account | Nothing | `release_term`, `sweep`, `prune`, every read |
| **Deployer** | Whoever runs `deploy_testnet.sh` | Calling `initialize` with the right parameters before anyone else does | `initialize` (once per contract) |
| **Token contract** | `Grant.token`, chosen by the sponsor | Moving balances correctly | Called by the escrow for every transfer |
| **Registry contract** | `Config.registry`, fixed at escrow init | Answering `is_verified` / `payout_of` truthfully | Decides where every payout goes |

The two admin roles are separate on purpose. The registry admin decides *who*
can be paid; the escrow admin decides *contested terms*. No single key can
both approve a payee and force a payment to it.

## Entrypoints

**Auth** is the address whose `require_auth` the call runs. "—" means the call
is permissionless. **Moves funds** means the call transfers tokens. **Crosses
boundary** lists the external contracts it calls.

### tuition-escrow

| Entrypoint | Auth | Moves funds | Crosses boundary | Notes |
|---|---|---|---|---|
| `initialize(admin, registry, dispute_window)` | — | no | — | Single-shot; first caller wins (see C2) |
| `create_grant(sponsor, beneficiary, institution, token, term_amount, terms_total)` | sponsor | **in**: sponsor → escrow | registry `is_verified`; token `transfer` | Full collateral up front |
| `create_scheduled_grant(sponsor, beneficiary, institution, token, term_amount, unlock_times)` | sponsor | **in**: sponsor → escrow | registry `is_verified`; token `transfer` | Schedule validated before transfer; immutable |
| `attest_term(grant_id, term_index)` | grant.institution | no | — | Next term only; starts window; refused for scheduled grants |
| `release_term(grant_id, term_index)` | — | **out**: escrow → payout | registry `payout_of`; token `transfer` | Traps if the institution is not `Verified` |
| `sweep(grant_ids)` | — | **out**: escrow → payout, ×≤20 | registry `try_payout_of`; token `transfer` | Skips entries that are not due; one term per grant |
| `dispute_term(grant_id, term_index)` | grant.sponsor | no | — | Inside window only; refused for scheduled grants |
| `resolve_dispute(grant_id, term_index, release)` | escrow admin | **out**: to payout or back to sponsor | registry `payout_of` (release path); token `transfer` | Release path traps for a suspended institution; refund path cannot trap on the registry |
| `cancel_grant(grant_id)` | grant.sponsor | **out**: escrow → sponsor | registry `try_payout_of` (scheduled grants only); token `transfer` | Refused while a claim is open |
| `prune(grant_ids)` | — | no | — | Removes completed or cancelled grant records, ×≤20; skips active and unknown ids |
| `get_grant`, `get_term`, `get_terms`, `get_schedule`, `locked_amount`, `get_config`, `next_grant_id` | — | no | — | Reads; extend TTL of entries they touch |
| `settleable(grant_ids)` | — | no | registry `try_payout_of` | Same eligibility as `sweep` |

### institution-registry

| Entrypoint | Auth | Status transition | Notes |
|---|---|---|---|
| `initialize(admin)` | — | — | Single-shot; first caller wins (see C2) |
| `register(caller, payout, name, country)` | caller | ∅ → Pending; Deactivated → Pending once the cooldown has passed | Permissionless; returning address keeps its list position |
| `verify(institution)` | registry admin | Pending / Suspended → Verified | Refuses Deactivated |
| `suspend(institution)` | registry admin | Verified → Suspended | |
| `deactivate(institution)` | institution.admin | Pending / Verified → Deactivated | Fixes `ReregisterAfter = now + cooldown` |
| `set_cooldown(seconds)` | registry admin | — | 1 s ≤ seconds ≤ 365 d; affects future deactivations only |
| `update_payout(institution, new_payout)` | institution.admin | — | Any status; no delay (see C4) |
| `propose_admin(new_admin)` | registry admin | — | Overwrites a pending proposal |
| `cancel_admin_proposal()` | registry admin | — | |
| `accept_admin()` | pending admin | — | Role moves only here |
| `get_institution`, `payout_of`, `is_verified`, `list`, `count`, `admin`, `pending_admin`, `cooldown`, `reregister_after` | — | — | `payout_of` errors unless Verified; the escrow depends on this |

## Trust boundaries in detail

1. **Escrow → registry.** The registry address is set once at `initialize`
   and cannot change. The escrow believes whatever `payout_of` returns, so a
   malicious or buggy registry decides where every released term goes. The
   escrow calls it through a locally declared interface (`registry.rs`), so
   any contract with those two functions would be accepted at initialisation.
2. **Escrow → token.** The token is chosen per grant by the sponsor and is not
   allowlisted. Every fund movement is a `transfer` call into it. The escrow
   keeps no per-token ledger: it assumes `transfer` moves exactly the amount
   requested, and it holds one pooled balance per token across all grants.
3. **Caller → escrow.** Authorisation is `require_auth` on an address stored in
   the grant (`sponsor`, `institution`) or the config (`admin`). There are no
   signature checks beyond the host's.
4. **Registry admin → everyone.** Verification is the root of payee trust.
   Suspension stops payouts immediately, including for terms that are
   already attested.
5. **Time.** Dispute windows and unlock times are compared against
   `env.ledger().timestamp()`, the ledger close time agreed by validators.

## Host assumptions

The contracts rely on the following Soroban host properties. If any of them
did not hold, an invariant in [invariants.md](invariants.md) would break.

- **No re-entrancy.** The host refuses to re-enter a contract that is already
  on the call stack. The escrow transfers tokens *before* writing the term's
  new status (for example in `release_term`), which is only safe because a
  malicious token cannot call back into the escrow mid-transfer.
- **Atomicity.** A trap anywhere reverts the whole transaction, including
  token transfers already made in it. `sweep` uses `try_payout_of` precisely so
  that one trapping grant does not revert the batch.
- **Archived entries never read as absent.** Persistent entries that expire are
  archived, not deleted, and must be restored before they can be read. Several
  defaults depend on this: `load_term` falls back to `Pending`, and `register`
  treats a missing `ReregisterAfter` as 0. Neither fallback can then be
  triggered by archival.
- **`require_auth` covers sub-invocations.** The sponsor's single signature
  on `create_grant` also authorises the token `transfer` from the sponsor that
  `create_grant` makes.
