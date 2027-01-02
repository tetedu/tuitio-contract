//! Regression tests pinning every fixed historical bug.
//!
//! Each test is named after the issue it protects and carries a comment
//! linking back to that issue or fix. CI runs this file with the rest of the
//! integration suite, so a refactor that reintroduces one of these defects
//! fails with a test name that names the bug.

mod common;

use common::{setup, typed_err, TERMS, TERM_AMOUNT, TIER1, WINDOW};
use institution_registry::{InstitutionStatus, RegistryError};
use soroban_sdk::{
    testutils::{storage::Persistent as _, Address as _, Ledger as _},
    vec, Address, String,
};
use tuition_escrow::{DataKey, DisputeTier, EscrowError, GrantStatus, TermStatus};

const DAY_IN_LEDGERS: u32 = 17_280;
const DAY_IN_SECONDS: u64 = 24 * 60 * 60;

/// #48: cancel_grant must refund exactly the remaining terms and never
/// underflow the remaining-term subtraction.
#[test]
fn regression_048_cancel_refund_equals_exactly_the_remaining_terms() {
    let f = setup();
    let grant_id = f.create();

    f.attest_and_wait(grant_id, 0);
    f.escrow.release_term(&grant_id, &0);
    f.attest_and_wait(grant_id, 1);
    f.escrow.release_term(&grant_id, &1);

    let sponsor_before = f.token.balance(&f.sponsor);
    f.escrow.cancel_grant(&grant_id);

    let remaining = TERMS - 2;
    assert_eq!(
        f.token.balance(&f.sponsor),
        sponsor_before + TERM_AMOUNT * i128::from(remaining)
    );
    assert_eq!(f.token.balance(&f.escrow.address), 0);
    assert_eq!(f.escrow.locked_amount(&grant_id), 0);
    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Cancelled);
    assert_eq!(
        f.escrow.get_grant(&grant_id).total_refunded,
        TERM_AMOUNT * i128::from(remaining)
    );
}

/// #50 / #155: a multi-year grant must stay readable because reads extend the
/// stored entry TTLs back past the 30-day threshold.
#[test]
fn regression_050_multi_year_grant_reads_extend_ttl() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);

    // Each step lands 61 days later: from a 90-day extended TTL that leaves
    // 29 days, below the 30-day threshold, so the read has to extend it.
    let step_ledgers = DAY_IN_LEDGERS * 61;
    let four_years = DAY_IN_LEDGERS * 365 * 4;
    let mut elapsed: u32 = 0;
    while elapsed < four_years {
        f.env.ledger().with_mut(|l| {
            l.sequence_number += step_ledgers;
            l.timestamp += 61 * DAY_IN_SECONDS;
        });
        elapsed += step_ledgers;

        let grant = f.escrow.get_grant(&grant_id);
        assert_eq!(grant.status, GrantStatus::Active);
        assert_eq!(grant.terms_total, TERMS);

        let term = f.escrow.get_term(&grant_id, &0);
        assert_eq!(term.status, TermStatus::Attested);

        let (grant_ttl, term_ttl) = f.env.as_contract(&f.escrow.address, || {
            (
                f.env
                    .storage()
                    .persistent()
                    .get_ttl(&DataKey::Grant(grant_id)),
                f.env
                    .storage()
                    .persistent()
                    .get_ttl(&DataKey::TermRecords(grant_id)),
            )
        });
        assert_eq!(grant_ttl, DAY_IN_LEDGERS * 90);
        assert!(term_ttl > 0, "packed term state must be extended on read");
    }
}

/// #51: re-registering an existing institution must be rejected instead of
/// silently overwriting its verified status, payout and metadata.
#[test]
fn regression_051_registry_reregistration_preserves_verified_record() {
    let f = setup();
    let before = f.registry.get_institution(&f.institution);
    assert_eq!(before.status, InstitutionStatus::Verified);

    let err = f
        .registry
        .try_register(
            &f.institution,
            &Address::generate(&f.env),
            &String::from_str(&f.env, "Attempted Takeover"),
            &String::from_str(&f.env, "NG"),
        )
        .expect_err("re-registration must fail")
        .expect("typed registry error");
    assert_eq!(err, RegistryError::InstitutionExists);

    let after = f.registry.get_institution(&f.institution);
    assert_eq!(after.status, InstitutionStatus::Verified);
    assert_eq!(after.payout, before.payout);
    assert_eq!(after.name, before.name);
    assert_eq!(after.registered_at, before.registered_at);
}

/// #202: a union-merge splice left a second payout in release_term, paying
/// every release twice. State must close before the single transfer.
#[test]
fn regression_202_release_term_pays_exactly_once() {
    let f = setup();
    let grant_id = f.create();
    f.attest_and_wait(grant_id, 0);

    f.escrow.release_term(&grant_id, &0);

    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
    assert_eq!(
        f.token.balance(&f.escrow.address),
        TERM_AMOUNT * i128::from(TERMS - 1)
    );
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Released
    );
    assert_eq!(f.escrow.get_grant(&grant_id).total_released, TERM_AMOUNT);
}

/// #202: sweep silently dropped its release counter and paid each term twice.
/// It must report and transfer exactly one term in this batch.
#[test]
fn regression_202_sweep_reports_and_pays_each_settled_term_once() {
    let f = setup();
    let first = f.create();
    let second = f.create();
    f.escrow.attest_term(&first, &0, &None);
    f.escrow.attest_term(&second, &0, &None);
    f.advance(WINDOW + 1);

    let released = f.escrow.sweep(&vec![&f.env, first, second]);

    assert_eq!(released, 2);
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT * 2);
    assert_eq!(f.escrow.get_term(&first, &0).status, TermStatus::Released);
    assert_eq!(f.escrow.get_term(&second, &0).status, TermStatus::Released);
}

/// #202: resolve_dispute inlined settle_dispute and then called it again, so
/// resolution failed after settling (and paid twice). It must settle once.
#[test]
fn regression_202_resolve_dispute_settles_exactly_once() {
    let f = setup();
    let grant_id = f.create();
    f.dispute(grant_id, 0);
    let sponsor_before = f.token.balance(&f.sponsor);

    f.escrow.resolve_dispute(&grant_id, &0, &false);

    assert_eq!(f.token.balance(&f.sponsor), sponsor_before + TERM_AMOUNT);
    assert_eq!(f.token.balance(&f.school_payout), 0);
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Refunded
    );
    assert_eq!(f.escrow.get_grant(&grant_id).total_refunded, TERM_AMOUNT);
    assert_eq!(f.escrow.get_grant(&grant_id).next_term, 1);
}

/// #202: dispute_term forgot to open the dispute record, making every tiered
/// resolution entrypoint unreachable.
#[test]
fn regression_202_dispute_term_opens_tier1_record() {
    let f = setup();
    let grant_id = f.create();
    f.configure_tiers(None, false, i128::MAX);
    f.dispute(grant_id, 0);

    let dispute = f.escrow.get_dispute(&grant_id, &0);
    assert_eq!(dispute.tier, DisputeTier::Tier1);
    assert!(!dispute.resolved);
    assert!(dispute.deadline > dispute.opened_at);

    f.advance(TIER1 + 1);
    f.escrow.escalate_to_admin(&f.sponsor, &grant_id, &0);
    assert_eq!(f.escrow.get_dispute(&grant_id, &0).tier, DisputeTier::Tier3);
}

/// #202: once a dispute escalates, the legacy admin path must not settle it
/// and take the outcome away from the escalated tier.
#[test]
fn regression_202_resolve_dispute_rejects_escalated_tier() {
    let f = setup();
    let grant_id = f.create();
    f.configure_tiers(Some(f.mediator.clone()), false, i128::MAX);
    f.dispute(grant_id, 0);
    f.advance(TIER1 + 1);
    f.escrow.escalate_to_mediator(&f.sponsor, &grant_id, &0);

    let err = typed_err(f.escrow.try_resolve_dispute(&grant_id, &0, &false));
    assert_eq!(err, EscrowError::InvalidDisputeTier);
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Disputed
    );
}

/// #202: archive derived settlement totals from the raw grant and deleted the
/// term records first, so an archived cancellation reported zero refunded.
#[test]
fn regression_202_archived_cancellation_keeps_payout_totals() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.cancel_grant(&grant_id);

    assert_eq!(f.escrow.archive(&vec![&f.env, grant_id]), 1);
    let archived = f.escrow.get_archived_grant(&grant_id);
    assert_eq!(archived.status, GrantStatus::Cancelled);
    assert_eq!(archived.total_refunded, TERM_AMOUNT * i128::from(TERMS));
}

/// #202: create_grant accepted a per-grant dispute window and discarded it.
#[test]
fn regression_202_create_grant_honours_dispute_window_override() {
    let f = setup();
    let override_window = 14 * DAY_IN_SECONDS;
    let grant_id = f.escrow.create_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &f.token.address,
        &TERM_AMOUNT,
        &TERMS,
        &Some(override_window),
    );

    assert_eq!(
        f.escrow.get_grant(&grant_id).dispute_window,
        override_window
    );
    f.escrow.attest_term(&grant_id, &0, &None);
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).release_after,
        f.env.ledger().timestamp() + override_window
    );
}

/// #202: the per-sponsor rate limit was never written, so it could not trip.
#[test]
fn regression_202_grant_rate_limit_counts_and_trips() {
    let f = setup();
    f.escrow.set_grant_rate_limit(&1, &1_000);
    f.create();

    let err = typed_err(f.escrow.try_create_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &f.token.address,
        &TERM_AMOUNT,
        &TERMS,
        &None,
    ));
    assert_eq!(err, EscrowError::RateLimitExceeded);
}

/// #202: suspend appeared to leave is_verified true for an appeal window while
/// payout_of refused immediately. Both predicates must agree at once.
#[test]
fn regression_202_suspension_is_immediate_in_verified_predicate() {
    let f = setup();
    f.registry.suspend(&f.institution);

    assert!(!f.registry.is_verified(&f.institution));
    assert!(f.registry.try_payout_of(&f.institution).is_err());
    let err = typed_err(f.escrow.try_create_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &f.token.address,
        &TERM_AMOUNT,
        &TERMS,
        &None,
    ));
    assert_eq!(err, EscrowError::InstitutionNotVerified);
}

/// #202: a cancelled grant left its pending recovery proposal behind, which
/// could later be executed against an already-emptied grant.
#[test]
fn regression_202_cancel_grant_clears_pending_recovery() {
    let f = setup();
    let grant_id = f.create();
    let recipient = Address::generate(&f.env);
    f.escrow.propose_recovery(&grant_id, &recipient);
    assert!(f.escrow.get_recovery(&grant_id).is_some());

    f.escrow.cancel_grant(&grant_id);

    assert!(f.escrow.get_recovery(&grant_id).is_none());
    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Cancelled);
}

/// #202: open_grant reported TokenNotAllowed for an address that is not a
/// token contract, hiding the real problem (a typo) behind the allowlist.
#[test]
fn regression_202_non_token_address_reports_invalid_token() {
    let f = setup();
    let not_a_token = Address::generate(&f.env);

    let err = typed_err(f.escrow.try_create_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &not_a_token,
        &TERM_AMOUNT,
        &TERMS,
        &None,
    ));
    assert_eq!(err, EscrowError::InvalidToken);
}
