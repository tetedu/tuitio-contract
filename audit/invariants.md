# Claimed invariants

Each invariant below is a property the contracts claim to uphold in every
reachable state. For each one we give where it is enforced and which tests
exercise it. Breaking any of them is a finding. If you find a case we have
not tested, it is probably a good place to look.

Tests named `property: …` are in `contracts/tuition-escrow/src/property_test.rs`
and run against random action sequences (attest, release, sweep, dispute,
resolve either way, cancel, advance time), checking after every step. The rest
are unit tests in each contract's `test.rs`.

## Custody and conservation

**E1. A grant is fully collateralised from the moment it exists.**
Creating a grant transfers `term_amount × terms_total` into the escrow in the
same transaction, and the multiplication is checked.
*Enforced:* `open_grant` (shared by `create_grant` and `create_scheduled_grant`).
*Tests:* `create_grant_pulls_full_commitment_into_escrow`,
`create_grant_rejects_overflowing_total`,
`scheduled_grant_is_fully_collateralised_and_records_its_schedule`.

**E2. Conservation.** For a token, sponsor balance + institution payout
balance + escrow balance is constant. The escrow never mints, burns or
strands value.
*Tests:* property `escrow_invariants_hold_under_any_action_sequence`,
property `scheduled_grant_invariants_hold_under_any_action_sequence`.

**E3. Escrow balance equals outstanding liability.** For an active grant the
escrow holds exactly `term_amount × (terms_total − next_term)` for it, which is
what `locked_amount` reports; for a completed or cancelled grant it holds 0.
With several grants in the same token, the escrow's balance of that token
equals the sum of their `locked_amount`s.
*Tests:* both invariant property tests (`assert_escrow_matches_liability`),
property `a_completed_grant_holds_nothing`.

**E4. Funds go to exactly two places.** Every transfer out of the escrow goes
either to the registry's current `payout_of(grant.institution)` or back to
`grant.sponsor`. The beneficiary never receives anything.
*Enforced:* `pay` is called only from `release_term`, `sweep`,
`resolve_dispute` and `cancel_grant`, with those two destinations.
*Tests:* `release_pays_the_school_not_the_student`,
`resolving_for_the_sponsor_refunds_and_advances`,
`cancel_refunds_every_unsettled_term`.

## Settlement ordering

**E5. Terms settle strictly in index order.** Every term before `next_term` is
`Released` or `Refunded`; every term after it is untouched `Pending`.
*Enforced:* `attest_term` and scheduled `release_term` require
`term_index == next_term`; `advance` is the only writer of `next_term`.
*Tests:* `attest_must_follow_term_order`,
`scheduled_terms_release_strictly_in_order`, both invariant property tests
(`assert_terms_consistent`).

**E6. `next_term` never decreases, and never exceeds `terms_total`.**
*Tests:* property `next_term_never_regresses`.

**E7. Each term pays out at most once.** A settled term is final and the grant
advances past it, so no path can pay it again.
*Tests:* `release_cannot_run_twice`, `a_released_scheduled_term_cannot_release_again`,
`sweep_is_idempotent_once_settled`.

**E8. Terminal states are terminal.** `Completed` and `Cancelled` grants
reject every state-changing call with `GrantNotActive`.
*Tests:* `completed_grant_rejects_further_attestation`,
`cancelling_a_completed_grant_is_refused`, `cancel_cannot_run_twice`.

## Timing

**E9. Attestation moves no money.**
*Tests:* `attest_starts_window_without_moving_funds`.

**E10. An attested term cannot release before its dispute window closes**, and
cannot be disputed after it has closed. The window is non-zero.
*Enforced:* `release_term` / `due_term` check `now ≥ release_after`;
`dispute_term` checks `now < release_after`; `initialize` rejects a zero window.
*Tests:* `release_is_blocked_while_window_is_open`,
`dispute_is_rejected_after_window_closes`, `initialize_rejects_zero_dispute_window`,
`sweep_skips_terms_still_inside_their_window`.

**E11. A scheduled term cannot release before its unlock time.** Schedules are
non-empty, at most 120 terms, strictly ascending and not in the past, and they
cannot be changed after creation.
*Tests:* `scheduled_term_is_locked_until_its_unlock_time`,
`create_scheduled_grant_rejects_malformed_schedules`, property
`scheduled_grant_invariants_hold_under_any_action_sequence`
(`assert_no_early_release`).

## Payee legitimacy

**E12. New grants only name `Verified` institutions.**
*Tests:* `create_grant_rejects_unverified_institution`,
`create_scheduled_grant_applies_the_usual_checks`,
`a_deactivated_institution_cannot_receive_new_grants_or_payouts`.

**E13. Nothing is ever paid to an institution that is not `Verified` at the
moment of payment.** `payout_of` errors for any other status, so
`release_term` and `resolve_dispute(release=true)` trap, and `sweep` skips.
*Tests:* `release_traps_for_a_suspended_institution`,
`sweep_isolates_a_suspended_institution`,
`sweep_skips_a_scheduled_grant_whose_institution_is_suspended`.

**E14. `sweep` and `settleable` agree.** Any id `settleable` returns is settled
by an immediate `sweep`, and nothing else is. Both use the same `due_term`
check and the same payout check.
*Tests:* `settleable_output_feeds_sweep_with_no_skips`,
`sweep_and_settleable_handle_scheduled_and_attested_grants_together`.

## Sponsor protection

**E15. A sponsor cannot pull funds out from under an open claim.** Cancelling
is refused while the current term is attested or disputed, and, for a
scheduled grant, once the current term has unlocked while the institution is
still payable.
*Tests:* `cancel_is_refused_while_a_claim_is_open`,
`cancel_is_refused_while_a_dispute_is_open`,
`an_unlocked_term_is_owed_and_blocks_cancellation`.

**E16. A scheduled grant cannot strand funds.** If an unlocked term cannot be
paid because the institution is no longer `Verified`, the sponsor can cancel
and recover it.
*Tests:* `an_unpayable_institution_cannot_strand_an_unlocked_term`.
(Attestation-based grants have a narrower guarantee; see
[known-limitations.md, C1](known-limitations.md#c1-an-attested-term-past-its-window-can-be-frozen).)

**E17. Pruning never touches an active grant.** `prune` removes only the records
of completed or cancelled grants, which hold no escrowed funds. Grant ids are
never reused, so leftover term and schedule records cannot attach to a new grant.
*Tests:* `prune_removes_only_completed_or_cancelled_grants`,
`a_pruned_scheduled_grant_is_no_longer_readable`.

## Authorisation

**A1. Each state-changing call requires exactly the party listed in
[scope.md](scope.md#entrypoints).** `release_term`, `sweep`, `prune` and the
reads are deliberately permissionless.
*Tests:* `attest_requires_the_institution_signature`,
`cancel_requires_the_sponsor_signature`,
`resolve_dispute_requires_the_admin_signature`,
`create_scheduled_grant_requires_the_sponsor_signature`,
`deactivation_without_the_institutions_signature_is_rejected`,
`set_cooldown_requires_the_registry_admin`, `scheduled_release_is_permissionless`.

**A2. `initialize` runs once per contract.**
*Tests:* `initialize_is_single_shot` (both contracts).

**A3. The registry admin role moves only when the incoming address accepts.**
*Tests:* `proposing_an_admin_does_not_move_the_role`,
`an_address_that_was_not_proposed_cannot_accept`.

## Registry state machine

**R1. Only `Verified` is payable.** `is_verified` is true and `payout_of`
succeeds only for `Verified` records.
*Tests:* `verify_makes_institution_payable`, `suspend_blocks_payout_lookup`,
`deactivating_blocks_payment_and_starts_the_default_cooldown`.

**R2. Allowed transitions:**

```
            register            verify (admin)           suspend (admin)
   ∅ ───────────────▶ Pending ───────────────▶ Verified ───────────────▶ Suspended
                         │                       │  ▲                        │
            deactivate   │          deactivate   │  └──── verify (admin) ────┘
          (institution)  ▼        (institution)  ▼
                      Deactivated ◀──────────────┘
                         │
                         └── register, once now ≥ reregister_after ──▶ Pending
```

No other transitions exist. In particular, `Suspended → Deactivated` is
refused (a suspension cannot be shed), and nothing leaves `Deactivated` except
re-registration.
*Tests:* `a_suspended_institution_cannot_deactivate`,
`the_admin_cannot_verify_a_deactivated_institution`,
`deactivating_twice_cannot_restart_the_cooldown`.

**R3. The cooldown is honoured and fixed when deactivation happens.** A
deactivated address cannot register before the `reregister_after` recorded at
deactivation, whatever the admin later sets `cooldown` to. The cooldown is
bounded to between 1 second and 365 days.
*Tests:* `re_registration_is_refused_during_the_cooldown`,
`changing_the_cooldown_does_not_move_a_running_one`,
`set_cooldown_rejects_zero_and_oversized_values`.

**R4. `list` positions are append-only, and `count` equals the number of
indexed addresses.** Each address appears once, even if it re-registers.
*Tests:* `list_agrees_with_count`, `a_returning_institution_is_not_indexed_twice`.
