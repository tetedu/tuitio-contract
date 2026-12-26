#![cfg(test)]
// Constants group digits to mirror USDC's 7-decimal precision (50_0000000 = 50 USDC).
#![allow(clippy::inconsistent_digit_grouping)]

use super::*;
use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
use soroban_sdk::{
    testutils::{
        storage::Persistent as _, Address as _, Events as _, Ledger as _, MockAuth, MockAuthInvoke,
    },
    token, vec, Address, Env, Event, IntoVal, String,
};

/// One academic term, priced in USDC's 7 decimals. 50.0000000 USDC.
const TERM_AMOUNT: i128 = 50_0000000;
const TERMS: u32 = 4;
const WINDOW: u64 = 7 * 24 * 60 * 60; // 7 days
const SPONSOR_FUNDING: i128 = 10_000_0000000;

struct Fixture<'a> {
    env: Env,
    escrow: TuitionEscrowClient<'a>,
    registry: InstitutionRegistryClient<'a>,
    token: token::TokenClient<'a>,
    sponsor: Address,
    beneficiary: Address,
    institution: Address,
    school_payout: Address,
    escrow_admin: Address,
}

fn setup() -> Fixture<'static> {
    let env = Env::default();
    env.mock_all_auths();

    let registry_admin = Address::generate(&env);
    let escrow_admin = Address::generate(&env);
    let sponsor = Address::generate(&env);
    let beneficiary = Address::generate(&env);
    let institution = Address::generate(&env);
    let school_payout = Address::generate(&env);
    let token_admin = Address::generate(&env);

    let registry_id = env.register(InstitutionRegistry, ());
    let registry = InstitutionRegistryClient::new(&env, &registry_id);
    registry.initialize(&registry_admin);

    let escrow_id = env.register(TuitionEscrow, ());
    let escrow = TuitionEscrowClient::new(&env, &escrow_id);
    escrow.initialize(&escrow_admin, &registry_id, &WINDOW);

    let sac = env.register_stellar_asset_contract_v2(token_admin);
    let token_id = sac.address();
    token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &SPONSOR_FUNDING);

    registry.register(
        &institution,
        &school_payout,
        &String::from_str(&env, "Kigali Technical College"),
        &String::from_str(&env, "RW"),
    );
    registry.verify(&institution);

    Fixture {
        env: env.clone(),
        escrow,
        registry,
        token: token::TokenClient::new(&env, &token_id),
        sponsor,
        beneficiary,
        institution,
        school_payout,
        escrow_admin,
    }
}

impl Fixture<'_> {
    fn create(&self) -> u64 {
        self.escrow.create_grant(
            &self.sponsor,
            &self.beneficiary,
            &self.institution,
            &self.token.address,
            &TERM_AMOUNT,
            &TERMS,
        )
    }

    fn advance(&self, seconds: u64) {
        let now = self.env.ledger().timestamp();
        self.env.ledger().with_mut(|l| l.timestamp = now + seconds);
    }

    /// Attest a term and let its dispute window elapse.
    fn attest_and_wait(&self, grant_id: u64, term: u32) {
        self.escrow.attest_term(&grant_id, &term, &None);
        self.advance(WINDOW + 1);
    }
}

// ----- creation -------------------------------------------------------------

#[test]
fn create_grant_pulls_full_commitment_into_escrow() {
    let f = setup();
    let grant_id = f.create();

    let total = TERM_AMOUNT * i128::from(TERMS);
    assert_eq!(f.token.balance(&f.escrow.address), total);
    assert_eq!(f.token.balance(&f.sponsor), SPONSOR_FUNDING - total);
    assert_eq!(f.escrow.locked_amount(&grant_id), total);

    let grant = f.escrow.get_grant(&grant_id);
    assert_eq!(grant.status, GrantStatus::Active);
    assert_eq!(grant.next_term, 0);
    assert_eq!(grant.terms_total, TERMS);
    assert_eq!(grant.beneficiary, f.beneficiary);
}

#[test]
fn escrow_invariant_tracks_each_token_independently() {
    let f = setup();
    let first_grant = f.create();

    let second_token_admin = Address::generate(&f.env);
    let second_token_id = f.env.register_stellar_asset_contract_v2(second_token_admin);
    let second_token_id = second_token_id.address();
    token::StellarAssetClient::new(&f.env, &second_token_id).mint(&f.sponsor, &SPONSOR_FUNDING);
    let second_token = token::TokenClient::new(&f.env, &second_token_id);
    let second_grant = f.escrow.create_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &second_token_id,
        &TERM_AMOUNT,
        &TERMS,
    );

    f.attest_and_wait(first_grant, 0);
    f.escrow.release_term(&first_grant, &0);

    assert_eq!(
        f.token.balance(&f.escrow.address),
        TERM_AMOUNT * i128::from(TERMS - 1)
    );
    assert_eq!(
        second_token.balance(&f.escrow.address),
        TERM_AMOUNT * i128::from(TERMS)
    );
    assert_eq!(
        f.escrow.locked_amount(&second_grant),
        TERM_AMOUNT * i128::from(TERMS)
    );
}

#[test]
fn create_grant_rejects_unverified_institution() {
    let f = setup();
    let unverified = Address::generate(&f.env);
    f.registry.register(
        &unverified,
        &Address::generate(&f.env),
        &String::from_str(&f.env, "Unvetted Academy"),
        &String::from_str(&f.env, "NG"),
    );
    // Registered but still Pending.
    let err = f
        .escrow
        .try_create_grant(
            &f.sponsor,
            &f.beneficiary,
            &unverified,
            &f.token.address,
            &TERM_AMOUNT,
            &TERMS,
        )
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::InstitutionNotVerified);
}

#[test]
fn create_grant_rejects_unknown_institution() {
    let f = setup();
    let ghost = Address::generate(&f.env);
    let err = f
        .escrow
        .try_create_grant(
            &f.sponsor,
            &f.beneficiary,
            &ghost,
            &f.token.address,
            &TERM_AMOUNT,
            &TERMS,
        )
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::InstitutionNotVerified);
}

#[test]
fn create_grant_rejects_bad_economics() {
    let f = setup();
    for (amount, terms, expected) in [
        (0i128, TERMS, EscrowError::InvalidAmount),
        (-1i128, TERMS, EscrowError::InvalidAmount),
        (TERM_AMOUNT, 0u32, EscrowError::InvalidTermCount),
    ] {
        let err = f
            .escrow
            .try_create_grant(
                &f.sponsor,
                &f.beneficiary,
                &f.institution,
                &f.token.address,
                &amount,
                &terms,
            )
            .err()
            .unwrap()
            .unwrap();
        assert_eq!(err, expected);
    }
}

#[test]
fn create_grant_rejects_overflowing_total() {
    let f = setup();
    let err = f
        .escrow
        .try_create_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &(i128::MAX / 2),
            &4u32,
        )
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::Overflow);
}

#[test]
fn grant_ids_increment() {
    let f = setup();
    assert_eq!(f.create(), 0);
    assert_eq!(f.create(), 1);
    assert_eq!(f.escrow.next_grant_id(), 2);
}

// ----- attestation ----------------------------------------------------------

#[test]
fn attest_starts_window_without_moving_funds() {
    let f = setup();
    let grant_id = f.create();
    let escrow_balance = f.token.balance(&f.escrow.address);

    f.escrow.attest_term(&grant_id, &0, &None);

    // This is the core safety property of attestation: it is a claim, not a payment.
    assert_eq!(f.token.balance(&f.escrow.address), escrow_balance);
    assert_eq!(f.token.balance(&f.school_payout), 0);

    let term = f.escrow.get_term(&grant_id, &0);
    assert_eq!(term.status, TermStatus::Attested);
    assert_eq!(term.release_after, term.attested_at + WINDOW);
}

#[test]
fn attest_must_follow_term_order() {
    let f = setup();
    let grant_id = f.create();
    let err = f
        .escrow
        .try_attest_term(&grant_id, &2, &None)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::OutOfOrderTerm);
}

#[test]
fn attest_rejects_term_beyond_grant() {
    let f = setup();
    let grant_id = f.create();
    let err = f
        .escrow
        .try_attest_term(&grant_id, &TERMS, &None)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotFound);
}

#[test]
fn attest_rejects_double_attestation() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    let err = f
        .escrow
        .try_attest_term(&grant_id, &0, &None)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotPending);
}

#[test]
fn attest_records_an_optional_evidence_hash() {
    let f = setup();
    let grant_id = f.create();
    let evidence = String::from_str(
        &f.env,
        "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi",
    );

    f.escrow.attest_term(&grant_id, &0, &Some(evidence.clone()));

    let term = f.escrow.get_term(&grant_id, &0);
    assert_eq!(term.status, TermStatus::Attested);
    assert_eq!(term.evidence_hash, Some(evidence));
}

#[test]
fn attest_rejects_an_empty_evidence_hash() {
    let f = setup();
    let grant_id = f.create();
    let empty = String::from_str(&f.env, "");
    let err = f
        .escrow
        .try_attest_term(&grant_id, &0, &Some(empty))
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::InvalidEvidenceHash);
}

#[test]
fn beneficiary_grants_lists_each_students_grants() {
    let f = setup();
    let first = f.create();
    let second = f.create();
    let other_student = Address::generate(&f.env);
    let other_grant = f.escrow.create_grant(
        &f.sponsor,
        &other_student,
        &f.institution,
        &f.token.address,
        &TERM_AMOUNT,
        &TERMS,
    );

    let mine = f.escrow.beneficiary_grants(&f.beneficiary);
    assert_eq!(mine.len(), 2);
    assert_eq!(mine.get(0).unwrap(), first);
    assert_eq!(mine.get(1).unwrap(), second);

    let theirs = f.escrow.beneficiary_grants(&other_student);
    assert_eq!(theirs.len(), 1);
    assert_eq!(theirs.get(0).unwrap(), other_grant);
}

#[test]
fn beneficiary_grants_is_empty_for_an_unknown_address() {
    let f = setup();
    assert_eq!(
        f.escrow
            .beneficiary_grants(&Address::generate(&f.env))
            .len(),
        0
    );
}

// ----- release --------------------------------------------------------------

#[test]
fn release_is_blocked_while_window_is_open() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    f.advance(WINDOW - 10);

    let err = f
        .escrow
        .try_release_term(&grant_id, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::DisputeWindowOpen);
}

#[test]
fn release_pays_the_school_not_the_student() {
    let f = setup();
    let grant_id = f.create();
    f.attest_and_wait(grant_id, 0);

    f.escrow.release_term(&grant_id, &0);

    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
    // The leakage this protocol exists to prevent.
    assert_eq!(f.token.balance(&f.beneficiary), 0);
    assert_eq!(
        f.escrow.locked_amount(&grant_id),
        TERM_AMOUNT * i128::from(TERMS - 1)
    );
    assert_eq!(f.escrow.get_grant(&grant_id).next_term, 1);
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Released
    );
}

#[test]
fn release_requires_attestation_first() {
    let f = setup();
    let grant_id = f.create();
    let err = f
        .escrow
        .try_release_term(&grant_id, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotAttested);
}

#[test]
fn release_cannot_run_twice() {
    let f = setup();
    let grant_id = f.create();
    f.attest_and_wait(grant_id, 0);
    f.escrow.release_term(&grant_id, &0);

    let err = f
        .escrow
        .try_release_term(&grant_id, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotAttested);
}

#[test]
fn full_lifecycle_completes_the_grant() {
    let f = setup();
    let grant_id = f.create();

    for term in 0..TERMS {
        f.attest_and_wait(grant_id, term);
        f.escrow.release_term(&grant_id, &term);
    }

    let grant = f.escrow.get_grant(&grant_id);
    assert_eq!(grant.status, GrantStatus::Completed);
    assert_eq!(grant.next_term, TERMS);
    assert_eq!(
        f.token.balance(&f.school_payout),
        TERM_AMOUNT * i128::from(TERMS)
    );
    assert_eq!(f.token.balance(&f.escrow.address), 0);
    assert_eq!(f.escrow.locked_amount(&grant_id), 0);
}

#[test]
fn completed_grant_rejects_further_attestation() {
    let f = setup();
    let grant_id = f.create();
    for term in 0..TERMS {
        f.attest_and_wait(grant_id, term);
        f.escrow.release_term(&grant_id, &term);
    }
    let err = f
        .escrow
        .try_attest_term(&grant_id, &0, &None)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::GrantNotActive);
}

#[test]
#[should_panic]
fn release_traps_for_a_suspended_institution() {
    let f = setup();
    let grant_id = f.create();
    f.attest_and_wait(grant_id, 0);

    // Fraud discovered between attestation and release.
    f.registry.suspend(&f.institution);

    // payout_of traps for a suspended institution, so the transfer cannot happen.
    f.escrow.release_term(&grant_id, &0);
}

// ----- disputes -------------------------------------------------------------

#[test]
fn dispute_freezes_the_term() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);

    f.escrow.dispute_term(&grant_id, &0);

    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Disputed
    );

    // Even after the window elapses, a disputed term cannot be released.
    f.advance(WINDOW + 1);
    let err = f
        .escrow
        .try_release_term(&grant_id, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotAttested);
}

#[test]
fn dispute_is_rejected_after_window_closes() {
    let f = setup();
    let grant_id = f.create();
    f.attest_and_wait(grant_id, 0);

    let err = f
        .escrow
        .try_dispute_term(&grant_id, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::DisputeWindowClosed);
}

// ----- dispute-window boundaries --------------------------------------------
// `release_term` is inclusive of `release_after` (blocked while
// `timestamp < release_after`), while `dispute_term` is exclusive at that
// second (blocked once `timestamp >= release_after`). These tests pin both
// sides at the exact boundary second.

fn set_time_to(f: &Fixture, timestamp: u64) {
    f.env.ledger().with_mut(|l| l.timestamp = timestamp);
}

#[test]
fn release_is_rejected_one_second_before_release_after() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    let release_after = f.escrow.get_term(&grant_id, &0).release_after;

    set_time_to(&f, release_after - 1);

    let err = f
        .escrow
        .try_release_term(&grant_id, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::DisputeWindowOpen);
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Attested
    );
    assert_eq!(f.token.balance(&f.school_payout), 0);
}

#[test]
fn release_is_allowed_at_exact_release_after() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    let release_after = f.escrow.get_term(&grant_id, &0).release_after;

    set_time_to(&f, release_after);

    f.escrow.release_term(&grant_id, &0);

    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Released
    );
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
    assert_eq!(f.escrow.get_grant(&grant_id).next_term, 1);
}

#[test]
fn dispute_is_allowed_one_second_before_release_after() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    let release_after = f.escrow.get_term(&grant_id, &0).release_after;

    set_time_to(&f, release_after - 1);

    f.escrow.dispute_term(&grant_id, &0);

    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Disputed
    );
}

#[test]
fn dispute_is_rejected_at_exact_release_after() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    let release_after = f.escrow.get_term(&grant_id, &0).release_after;

    set_time_to(&f, release_after);

    let err = f
        .escrow
        .try_dispute_term(&grant_id, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::DisputeWindowClosed);
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Attested
    );
}

/// At the exact `release_after` second, release is allowed while dispute is
/// rejected. Two grants attested at the same timestamp make both outcomes
/// visible at the same instant.
#[test]
fn exact_release_after_second_allows_release_but_not_dispute() {
    let f = setup();
    let releasable = f.create();
    let disputable = f.create();
    f.escrow.attest_term(&releasable, &0, &None);
    f.escrow.attest_term(&disputable, &0, &None);
    let release_after = f.escrow.get_term(&releasable, &0).release_after;
    assert_eq!(
        f.escrow.get_term(&disputable, &0).release_after,
        release_after
    );

    set_time_to(&f, release_after);

    f.escrow.release_term(&releasable, &0);
    let err = f
        .escrow
        .try_dispute_term(&disputable, &0)
        .err()
        .unwrap()
        .unwrap();

    assert_eq!(err, EscrowError::DisputeWindowClosed);
    assert_eq!(
        f.escrow.get_term(&releasable, &0).status,
        TermStatus::Released
    );
    assert_eq!(
        f.escrow.get_term(&disputable, &0).status,
        TermStatus::Attested
    );
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
}

#[test]
fn dispute_requires_an_attested_term() {
    let f = setup();
    let grant_id = f.create();
    let err = f
        .escrow
        .try_dispute_term(&grant_id, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotAttested);
}

#[test]
fn resolving_for_the_school_pays_out_and_advances() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    f.escrow.dispute_term(&grant_id, &0);

    f.escrow.resolve_dispute(&grant_id, &0, &true);

    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
    assert_eq!(
        f.token.balance(&f.sponsor),
        SPONSOR_FUNDING - TERM_AMOUNT * i128::from(TERMS)
    );
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Released
    );
    assert_eq!(f.escrow.get_grant(&grant_id).next_term, 1);
}

#[test]
fn resolving_for_the_sponsor_refunds_and_advances() {
    let f = setup();
    let grant_id = f.create();
    let after_funding = f.token.balance(&f.sponsor);
    f.escrow.attest_term(&grant_id, &0, &None);
    f.escrow.dispute_term(&grant_id, &0);

    f.escrow.resolve_dispute(&grant_id, &0, &false);

    assert_eq!(f.token.balance(&f.school_payout), 0);
    assert_eq!(f.token.balance(&f.sponsor), after_funding + TERM_AMOUNT);
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Refunded
    );
    // A refunded term still consumes its slot; the grant moves on.
    assert_eq!(f.escrow.get_grant(&grant_id).next_term, 1);
}

#[test]
fn resolve_requires_a_disputed_term() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    let err = f
        .escrow
        .try_resolve_dispute(&grant_id, &0, &true)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotDisputed);
}

#[test]
fn grant_can_finish_through_a_refunded_term() {
    let f = setup();
    let grant_id = f.create();

    // Term 0 disputed and refunded, terms 1..n released normally.
    f.escrow.attest_term(&grant_id, &0, &None);
    f.escrow.dispute_term(&grant_id, &0);
    f.escrow.resolve_dispute(&grant_id, &0, &false);

    for term in 1..TERMS {
        f.attest_and_wait(grant_id, term);
        f.escrow.release_term(&grant_id, &term);
    }

    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Completed);
    assert_eq!(
        f.token.balance(&f.school_payout),
        TERM_AMOUNT * i128::from(TERMS - 1)
    );
    assert_eq!(f.token.balance(&f.escrow.address), 0);
}

// ----- cancellation ---------------------------------------------------------

#[test]
fn cancel_refunds_every_unsettled_term() {
    let f = setup();
    let grant_id = f.create();
    f.attest_and_wait(grant_id, 0);
    f.escrow.release_term(&grant_id, &0);

    f.escrow.cancel_grant(&grant_id);

    let grant = f.escrow.get_grant(&grant_id);
    assert_eq!(grant.status, GrantStatus::Cancelled);
    assert_eq!(f.token.balance(&f.escrow.address), 0);
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
    assert_eq!(f.token.balance(&f.sponsor), SPONSOR_FUNDING - TERM_AMOUNT);
    assert_eq!(f.escrow.locked_amount(&grant_id), 0);
}

#[test]
fn cancel_is_refused_while_a_claim_is_open() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);

    let err = f.escrow.try_cancel_grant(&grant_id).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::SettlementInFlight);
}

#[test]
fn cancel_is_refused_while_a_dispute_is_open() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    f.escrow.dispute_term(&grant_id, &0);

    let err = f.escrow.try_cancel_grant(&grant_id).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::SettlementInFlight);
}

#[test]
fn cancel_refund_equals_exactly_the_remaining_terms() {
    for settled in 0..TERMS {
        let f = setup();
        let grant_id = f.create();
        for term in 0..settled {
            f.attest_and_wait(grant_id, term);
            f.escrow.release_term(&grant_id, &term);
        }
        let remaining = TERMS - settled;
        let sponsor_before = f.token.balance(&f.sponsor);

        f.escrow.cancel_grant(&grant_id);

        let expected_refund = TERM_AMOUNT * i128::from(remaining);
        assert_eq!(
            f.token.balance(&f.sponsor),
            sponsor_before + expected_refund,
            "settled {settled} of {TERMS}: refund must equal remaining terms"
        );
        assert_eq!(
            f.token.balance(&f.escrow.address),
            0,
            "no tokens remain stranded after cancelling"
        );
        assert_eq!(f.escrow.locked_amount(&grant_id), 0);
        assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Cancelled);
    }
}

#[test]
fn cancel_cannot_run_twice() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.cancel_grant(&grant_id);
    let err = f.escrow.try_cancel_grant(&grant_id).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::GrantNotActive);
}

#[test]
fn cancelling_a_completed_grant_is_refused() {
    let f = setup();
    let grant_id = f.create();
    for term in 0..TERMS {
        f.attest_and_wait(grant_id, term);
        f.escrow.release_term(&grant_id, &term);
    }
    let err = f.escrow.try_cancel_grant(&grant_id).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::GrantNotActive);
}

// ----- lifecycle totals -----------------------------------------------------

#[test]
fn lifecycle_totals_track_released_refunded_and_disputed_amounts() {
    let f = setup();
    let grant_id = f.create();

    // Term 0 released normally.
    f.attest_and_wait(grant_id, 0);
    f.escrow.release_term(&grant_id, &0);

    // Term 1 disputed and refunded to the sponsor.
    f.escrow.attest_term(&grant_id, &1, &None);
    f.escrow.dispute_term(&grant_id, &1);
    f.escrow.resolve_dispute(&grant_id, &1, &false);

    // Remaining terms released normally, completing the grant.
    for term in 2..TERMS {
        f.attest_and_wait(grant_id, term);
        f.escrow.release_term(&grant_id, &term);
    }

    let grant = f.escrow.get_grant(&grant_id);
    assert_eq!(grant.status, GrantStatus::Completed);
    assert_eq!(grant.total_released, TERM_AMOUNT * i128::from(TERMS - 1));
    assert_eq!(grant.total_refunded, TERM_AMOUNT);
    assert_eq!(grant.total_disputed, TERM_AMOUNT);
}

#[test]
fn cancellation_totals_include_the_remainder_refund() {
    let f = setup();
    let grant_id = f.create();
    f.attest_and_wait(grant_id, 0);
    f.escrow.release_term(&grant_id, &0);

    f.escrow.cancel_grant(&grant_id);

    let grant = f.escrow.get_grant(&grant_id);
    assert_eq!(grant.status, GrantStatus::Cancelled);
    assert_eq!(grant.total_released, TERM_AMOUNT);
    assert_eq!(grant.total_refunded, TERM_AMOUNT * i128::from(TERMS - 1));
    assert_eq!(grant.total_disputed, 0);
}

#[test]
fn completing_a_grant_emits_the_lifecycle_summary_event() {
    let f = setup();
    let grant_id = f.create();
    for term in 0..TERMS - 1 {
        f.attest_and_wait(grant_id, term);
        f.escrow.release_term(&grant_id, &term);
    }
    f.attest_and_wait(grant_id, TERMS - 1);

    f.escrow.release_term(&grant_id, &(TERMS - 1));

    let expected = events::GrantLifecycleComplete {
        grant_id,
        status: GrantStatus::Completed,
        total_released: TERM_AMOUNT * i128::from(TERMS),
        total_refunded: 0,
        total_disputed: 0,
    };
    let expected = expected.to_xdr(&f.env, &f.escrow.address);
    let emitted = f.env.events().all().filter_by_contract(&f.escrow.address);
    assert!(
        emitted.events().iter().any(|event| event == &expected),
        "completion must emit the lifecycle summary event"
    );
}

#[test]
fn cancelling_a_grant_emits_the_lifecycle_summary_event() {
    let f = setup();
    let grant_id = f.create();

    f.escrow.cancel_grant(&grant_id);

    let expected = events::GrantLifecycleComplete {
        grant_id,
        status: GrantStatus::Cancelled,
        total_released: 0,
        total_refunded: TERM_AMOUNT * i128::from(TERMS),
        total_disputed: 0,
    };
    let expected = expected.to_xdr(&f.env, &f.escrow.address);
    let emitted = f.env.events().all().filter_by_contract(&f.escrow.address);
    assert!(
        emitted.events().iter().any(|event| event == &expected),
        "cancellation must emit the lifecycle summary event"
    );
}

// ----- pruning --------------------------------------------------------------

#[test]
fn prune_removes_only_completed_or_cancelled_grants() {
    let f = setup();
    let completed = f.create();
    let cancelled = f.create();
    let active = f.create();

    for term in 0..TERMS {
        f.attest_and_wait(completed, term);
        f.escrow.release_term(&completed, &term);
    }
    f.escrow.cancel_grant(&cancelled);

    let pruned = f
        .escrow
        .prune(&vec![&f.env, completed, cancelled, active, 99]);

    assert_eq!(pruned, 2);
    assert_eq!(
        f.escrow.try_get_grant(&completed).err().unwrap().unwrap(),
        EscrowError::GrantNotFound
    );
    assert_eq!(
        f.escrow.try_get_grant(&cancelled).err().unwrap().unwrap(),
        EscrowError::GrantNotFound
    );
    assert_eq!(f.escrow.get_grant(&active).status, GrantStatus::Active);
}

#[test]
fn prune_rejects_an_oversized_batch() {
    let f = setup();
    let mut ids = soroban_sdk::Vec::new(&f.env);
    for id in 0..=MAX_PRUNE as u64 {
        ids.push_back(id);
    }

    let err = f.escrow.try_prune(&ids).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::BatchTooLarge);
}

#[test]
fn prune_removes_pruned_grants_from_the_beneficiary_index() {
    let f = setup();
    let completed = f.create();
    let cancelled = f.create();
    let active = f.create();

    for term in 0..TERMS {
        f.attest_and_wait(completed, term);
        f.escrow.release_term(&completed, &term);
    }
    f.escrow.cancel_grant(&cancelled);

    f.escrow.prune(&vec![&f.env, completed, cancelled, active]);

    let grants = f.escrow.beneficiary_grants(&f.beneficiary);
    assert_eq!(grants.len(), 1);
    assert_eq!(grants.get(0).unwrap(), active);
}

// ----- configuration and lookups --------------------------------------------

#[test]
fn initialize_is_single_shot() {
    let f = setup();
    let err = f
        .escrow
        .try_initialize(&f.escrow_admin, &f.registry.address, &WINDOW)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::AlreadyInitialized);
}

#[test]
fn initialize_rejects_zero_dispute_window() {
    let env = Env::default();
    env.mock_all_auths();
    let escrow = TuitionEscrowClient::new(&env, &env.register(TuitionEscrow, ()));
    let err = escrow
        .try_initialize(&Address::generate(&env), &Address::generate(&env), &0u64)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::InvalidDisputeWindow);
}

#[test]
fn config_is_readable() {
    let f = setup();
    let config = f.escrow.get_config();
    assert_eq!(config.admin, f.escrow_admin);
    assert_eq!(config.registry, f.registry.address);
    assert_eq!(config.dispute_window, WINDOW);
}

#[test]
fn unknown_grant_is_reported() {
    let f = setup();
    let err = f.escrow.try_get_grant(&999).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::GrantNotFound);
}

#[test]
fn unattested_terms_default_to_pending() {
    let f = setup();
    let grant_id = f.create();
    let term = f.escrow.get_term(&grant_id, &3);
    assert_eq!(term.status, TermStatus::Pending);
    assert_eq!(term.attested_at, 0);
    assert_eq!(term.release_after, 0);
}

#[test]
fn get_terms_returns_the_full_timeline_in_order() {
    let f = setup();
    let grant_id = f.create();
    // Settle the first term; the rest have never been stored.
    f.attest_and_wait(grant_id, 0);
    f.escrow.release_term(&grant_id, &0);

    let terms = f.escrow.get_terms(&grant_id);
    assert_eq!(terms.len(), TERMS);
    // Position is the term index: the settled one first, then synthesised
    // Pending defaults for the terms that were never written.
    assert_eq!(terms.get(0).unwrap().status, TermStatus::Released);
    for i in 1..TERMS {
        let term = terms.get(i).unwrap();
        assert_eq!(term.status, TermStatus::Pending);
        assert_eq!(term.attested_at, 0);
        assert_eq!(term.release_after, 0);
    }
}

#[test]
fn get_terms_reports_unknown_grant() {
    let f = setup();
    let err = f.escrow.try_get_terms(&999).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::GrantNotFound);
}

// ----- authorisation --------------------------------------------------------

/// Replaces the blanket auth mock with one authorization entry for `signer`
/// covering `fn_name` with `args`. Used to prove a call accepts only its
/// required principal and rejects a valid signer for a different role.
fn authorize_only(
    env: &Env,
    signer: &Address,
    contract: &Address,
    fn_name: &str,
    args: soroban_sdk::Vec<soroban_sdk::Val>,
) {
    env.mock_auths(&[MockAuth {
        address: signer,
        invoke: &MockAuthInvoke {
            contract,
            fn_name,
            args,
            sub_invokes: &[],
        },
    }]);
}

#[test]
#[should_panic]
fn attest_requires_the_institution_signature() {
    let f = setup();
    let grant_id = f.create();
    // Drop the blanket auth mock so require_auth is actually enforced.
    f.env.set_auths(&[]);
    f.escrow.attest_term(&grant_id, &0, &None);
}

#[test]
#[should_panic]
fn cancel_requires_the_sponsor_signature() {
    let f = setup();
    let grant_id = f.create();
    f.env.set_auths(&[]);
    f.escrow.cancel_grant(&grant_id);
}

#[test]
#[should_panic]
fn resolve_dispute_requires_the_admin_signature() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    f.escrow.dispute_term(&grant_id, &0);
    f.env.set_auths(&[]);
    f.escrow.resolve_dispute(&grant_id, &0, &true);
}

#[test]
fn initialize_rejects_a_wrong_signer() {
    let env = Env::default();
    let admin = Address::generate(&env);
    let registry = Address::generate(&env);
    let intruder = Address::generate(&env);
    let escrow = TuitionEscrowClient::new(&env, &env.register(TuitionEscrow, ()));

    authorize_only(
        &env,
        &intruder,
        &escrow.address,
        "initialize",
        (&admin, &registry, WINDOW).into_val(&env),
    );

    assert!(escrow.try_initialize(&admin, &registry, &WINDOW).is_err());
    assert_eq!(
        escrow.try_get_config().err().unwrap().unwrap(),
        EscrowError::NotInitialized
    );
}

#[test]
fn create_grant_rejects_a_wrong_signer() {
    let f = setup();
    // The beneficiary signs, not the sponsor whose funds would be pulled.
    authorize_only(
        &f.env,
        &f.beneficiary,
        &f.escrow.address,
        "create_grant",
        (
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            TERM_AMOUNT,
            TERMS,
        )
            .into_val(&f.env),
    );

    assert!(f
        .escrow
        .try_create_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &TERM_AMOUNT,
            &TERMS,
        )
        .is_err());
    assert_eq!(f.escrow.next_grant_id(), 0);
    assert_eq!(f.token.balance(&f.sponsor), SPONSOR_FUNDING);
    assert_eq!(f.token.balance(&f.escrow.address), 0);
}

#[test]
fn attest_term_rejects_a_wrong_signer() {
    let f = setup();
    let grant_id = f.create();
    // The sponsor signs, not the institution whose term is attested.
    authorize_only(
        &f.env,
        &f.sponsor,
        &f.escrow.address,
        "attest_term",
        (grant_id, 0u32).into_val(&f.env),
    );

    assert!(f.escrow.try_attest_term(&grant_id, &0, &None).is_err());
    let term = f.escrow.get_term(&grant_id, &0);
    assert_eq!(term.status, TermStatus::Pending);
    assert_eq!(term.attested_at, 0);
    assert_eq!(f.escrow.get_grant(&grant_id).next_term, 0);
}

#[test]
fn dispute_term_rejects_a_wrong_signer() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    // The institution signs, not the sponsor whose term claim is disputed.
    authorize_only(
        &f.env,
        &f.institution,
        &f.escrow.address,
        "dispute_term",
        (grant_id, 0u32).into_val(&f.env),
    );

    assert!(f.escrow.try_dispute_term(&grant_id, &0).is_err());
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Attested
    );
}

#[test]
fn resolve_dispute_rejects_a_wrong_signer() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    f.escrow.dispute_term(&grant_id, &0);
    let escrow_balance = f.token.balance(&f.escrow.address);
    // The sponsor signs, not the escrow admin.
    authorize_only(
        &f.env,
        &f.sponsor,
        &f.escrow.address,
        "resolve_dispute",
        (grant_id, 0u32, true).into_val(&f.env),
    );

    assert!(f.escrow.try_resolve_dispute(&grant_id, &0, &true).is_err());
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Disputed
    );
    assert_eq!(f.escrow.get_grant(&grant_id).next_term, 0);
    assert_eq!(f.token.balance(&f.escrow.address), escrow_balance);
}

#[test]
fn cancel_grant_rejects_a_wrong_signer() {
    let f = setup();
    let grant_id = f.create();
    let escrow_balance = f.token.balance(&f.escrow.address);
    // The institution signs, not the sponsor whose refund is claimed.
    authorize_only(
        &f.env,
        &f.institution,
        &f.escrow.address,
        "cancel_grant",
        (grant_id,).into_val(&f.env),
    );

    assert!(f.escrow.try_cancel_grant(&grant_id).is_err());
    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Active);
    assert_eq!(f.token.balance(&f.escrow.address), escrow_balance);
}

#[test]
fn release_term_and_sweep_need_no_signer() {
    let f = setup();
    let a = f.create();
    let b = f.create();
    f.escrow.attest_term(&a, &0, &None);
    f.escrow.attest_term(&b, &0, &None);
    f.advance(WINDOW + 1);

    // Drop every mock auth: settlement is permissionless by design.
    f.env.set_auths(&[]);

    f.escrow.release_term(&a, &0);
    assert_eq!(f.escrow.sweep(&vec![&f.env, b]), 1);
    assert_eq!(f.escrow.get_term(&a, &0).status, TermStatus::Released);
    assert_eq!(f.escrow.get_term(&b, &0).status, TermStatus::Released);
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT * 2);
}

#[test]
fn initialize_emits_a_genesis_event() {
    let env = Env::default();
    env.mock_all_auths();
    let escrow = TuitionEscrowClient::new(&env, &env.register(TuitionEscrow, ()));

    escrow.initialize(&Address::generate(&env), &Address::generate(&env), &WINDOW);

    assert_eq!(
        env.events().all().events().len(),
        1,
        "initialize should publish exactly one genesis event"
    );
}

// ----- batch sweep ----------------------------------------------------------

#[test]
fn sweep_settles_every_due_term() {
    let f = setup();
    let a = f.create();
    let b = f.create();
    f.escrow.attest_term(&a, &0, &None);
    f.escrow.attest_term(&b, &0, &None);
    f.advance(WINDOW + 1);

    let released = f.escrow.sweep(&vec![&f.env, a, b]);

    assert_eq!(released, 2);
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT * 2);
    assert_eq!(f.escrow.get_term(&a, &0).status, TermStatus::Released);
    assert_eq!(f.escrow.get_term(&b, &0).status, TermStatus::Released);
    assert_eq!(f.escrow.get_grant(&a).next_term, 1);
}

#[test]
fn sweep_skips_terms_still_inside_their_window() {
    let f = setup();
    let due = f.create();
    let fresh = f.create();
    f.escrow.attest_term(&due, &0, &None);
    f.advance(WINDOW + 1);
    // Attested after the clock moved, so this one is still disputable.
    f.escrow.attest_term(&fresh, &0, &None);

    let released = f.escrow.sweep(&vec![&f.env, due, fresh]);

    assert_eq!(released, 1, "only the grant past its window settles");
    assert_eq!(f.escrow.get_term(&due, &0).status, TermStatus::Released);
    assert_eq!(f.escrow.get_term(&fresh, &0).status, TermStatus::Attested);
}

#[test]
fn sweep_skips_unattested_cancelled_and_unknown_grants() {
    let f = setup();
    let due = f.create();
    let unattested = f.create();
    let cancelled = f.create();
    f.escrow.attest_term(&due, &0, &None);
    f.advance(WINDOW + 1);
    f.escrow.cancel_grant(&cancelled);

    // 999 does not exist at all.
    let released = f
        .escrow
        .sweep(&vec![&f.env, due, unattested, cancelled, 999]);

    assert_eq!(released, 1);
    assert_eq!(
        f.escrow.get_term(&unattested, &0).status,
        TermStatus::Pending
    );
    assert_eq!(
        f.escrow.get_grant(&cancelled).status,
        GrantStatus::Cancelled
    );
}

/// The reason the cross-contract call goes through `try_`: a suspended
/// institution makes `payout_of` trap, and that must not take the whole batch
/// down with it.
#[test]
fn sweep_isolates_a_suspended_institution() {
    let f = setup();
    let blocked = f.create();
    f.escrow.attest_term(&blocked, &0, &None);
    f.advance(WINDOW + 1);

    // A second institution that is still in good standing.
    let other_school = Address::generate(&f.env);
    let other_payout = Address::generate(&f.env);
    f.registry.register(
        &other_school,
        &other_payout,
        &String::from_str(&f.env, "Second College"),
        &String::from_str(&f.env, "NG"),
    );
    f.registry.verify(&other_school);
    let healthy = f.escrow.create_grant(
        &f.sponsor,
        &f.beneficiary,
        &other_school,
        &f.token.address,
        &TERM_AMOUNT,
        &TERMS,
    );
    f.escrow.attest_term(&healthy, &0, &None);
    f.advance(WINDOW + 1);

    // Fraud found at the first school after it had already attested.
    f.registry.suspend(&f.institution);

    let released = f.escrow.sweep(&vec![&f.env, blocked, healthy]);

    assert_eq!(released, 1, "the healthy grant still settles");
    assert_eq!(f.token.balance(&other_payout), TERM_AMOUNT);
    // The suspended school is paid nothing and its term stays claimable.
    assert_eq!(f.escrow.get_term(&blocked, &0).status, TermStatus::Attested);
    assert_eq!(f.token.balance(&f.school_payout), 0);
}

#[test]
fn sweep_rejects_an_oversized_batch() {
    let f = setup();
    let mut ids = soroban_sdk::Vec::new(&f.env);
    for i in 0..=MAX_SWEEP as u64 {
        ids.push_back(i);
    }
    let err = f.escrow.try_sweep(&ids).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::BatchTooLarge);
}

#[test]
fn sweep_of_an_empty_batch_releases_nothing() {
    let f = setup();
    assert_eq!(f.escrow.sweep(&vec![&f.env]), 0);
}

#[test]
fn sweep_completes_a_grant_on_its_final_term() {
    let f = setup();
    let grant_id = f.create();
    // Settle every term but the last through the normal path.
    for term in 0..TERMS - 1 {
        f.attest_and_wait(grant_id, term);
        f.escrow.release_term(&grant_id, &term);
    }
    f.attest_and_wait(grant_id, TERMS - 1);

    assert_eq!(f.escrow.sweep(&vec![&f.env, grant_id]), 1);
    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Completed);
    assert_eq!(f.token.balance(&f.escrow.address), 0);
}

#[test]
fn sweep_is_idempotent_once_settled() {
    let f = setup();
    let grant_id = f.create();
    f.attest_and_wait(grant_id, 0);

    assert_eq!(f.escrow.sweep(&vec![&f.env, grant_id]), 1);
    // Nothing is attested now, so a repeat sweep pays nothing more.
    assert_eq!(f.escrow.sweep(&vec![&f.env, grant_id]), 0);
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
}

// ----- storage TTL ----------------------------------------------------------

/// A multi-year grant must stay readable even when the ledger moves far past
/// the entry and instance TTL windows, provided the entries are touched on
/// the contract's `extend_ttl` cadence.
#[test]
fn grant_and_term_entries_survive_a_multi_year_grant() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);

    // Step just past the 90-day entry TTL minus the 30-day threshold, so each
    // read finds the entries near expiry and extends them back to 90 days.
    let step_ledgers = DAY_IN_LEDGERS * 61;
    let step_seconds = 61 * 24 * 60 * 60;
    let four_years = DAY_IN_LEDGERS * 365 * 4;
    let mut elapsed: u32 = 0;

    while elapsed < four_years {
        f.env.ledger().with_mut(|l| {
            l.sequence_number += step_ledgers;
            l.timestamp += step_seconds;
        });
        elapsed += step_ledgers;

        let grant = f.escrow.get_grant(&grant_id);
        assert_eq!(grant.status, GrantStatus::Active);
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
                    .get_ttl(&DataKey::Term(grant_id, 0)),
            )
        });
        assert_eq!(grant_ttl, ENTRY_TTL_EXTEND);
        assert_eq!(term_ttl, ENTRY_TTL_EXTEND);
    }

    assert!(elapsed >= four_years);
    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Active);
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Attested
    );
}

// ----- settleable preview ----------------------------------------------------

#[test]
fn settleable_returns_only_the_grants_past_their_window() {
    let f = setup();
    let due = f.create();
    let fresh = f.create();
    f.escrow.attest_term(&due, &0, &None);
    f.advance(WINDOW + 1);
    // Attested after the clock moved, so this one is still disputable.
    f.escrow.attest_term(&fresh, &0, &None);

    let queue = f.escrow.settleable(&vec![&f.env, due, fresh]);

    assert_eq!(
        queue.len(),
        1,
        "only the grant past its window is settleable"
    );
    assert_eq!(queue.get(0).unwrap(), due);
    // A preview moves no money and does not settle anything.
    assert_eq!(f.escrow.get_term(&due, &0).status, TermStatus::Attested);
    assert_eq!(f.token.balance(&f.school_payout), 0);
}

#[test]
fn settleable_skips_unknown_cancelled_and_unattested_grants() {
    let f = setup();
    let due = f.create();
    let unattested = f.create();
    let cancelled = f.create();
    f.escrow.attest_term(&due, &0, &None);
    f.advance(WINDOW + 1);
    f.escrow.cancel_grant(&cancelled);

    // 999 does not exist at all.
    let queue = f
        .escrow
        .settleable(&vec![&f.env, due, unattested, cancelled, 999]);

    assert_eq!(queue.len(), 1);
    assert_eq!(queue.get(0).unwrap(), due);
}

/// A term the registry would refuse to pay out is not in fact settleable, so it
/// must not appear in the queue — the same suspension guard `sweep` applies.
#[test]
fn settleable_excludes_a_suspended_institution() {
    let f = setup();
    let blocked = f.create();
    f.escrow.attest_term(&blocked, &0, &None);
    f.advance(WINDOW + 1);

    assert_eq!(
        f.escrow.settleable(&vec![&f.env, blocked]).len(),
        1,
        "due while the school is in good standing"
    );

    f.registry.suspend(&f.institution);

    assert_eq!(
        f.escrow.settleable(&vec![&f.env, blocked]).len(),
        0,
        "suspended school drops out of the settlement queue"
    );
}

/// The whole point of the view: whatever it returns can be handed straight to
/// `sweep` and every entry settles, with none skipped.
#[test]
fn settleable_output_feeds_sweep_with_no_skips() {
    let f = setup();
    let due = f.create();
    let fresh = f.create();
    f.escrow.attest_term(&due, &0, &None);
    f.advance(WINDOW + 1);
    f.escrow.attest_term(&fresh, &0, &None);

    let queue = f.escrow.settleable(&vec![&f.env, due, fresh]);
    let released = f.escrow.sweep(&queue);

    assert_eq!(released, queue.len(), "every queued grant settles");
    assert_eq!(released, 1);
    assert_eq!(f.escrow.get_term(&due, &0).status, TermStatus::Released);
}

#[test]
fn settleable_rejects_an_oversized_batch() {
    let f = setup();
    let mut ids = soroban_sdk::Vec::new(&f.env);
    for i in 0..=MAX_SWEEP as u64 {
        ids.push_back(i);
    }
    let err = f.escrow.try_settleable(&ids).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::BatchTooLarge);
}

// ----- boundary values ------------------------------------------------------

#[test]
fn zero_amount_grant_is_rejected_without_moving_funds() {
    let f = setup();
    let sponsor_before = f.token.balance(&f.sponsor);
    let escrow_before = f.token.balance(&f.escrow.address);
    let next_id_before = f.escrow.next_grant_id();

    let err = f
        .escrow
        .try_create_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &0,
            &3,
        )
        .err()
        .unwrap()
        .unwrap();

    assert_eq!(err, EscrowError::InvalidAmount);
    assert_eq!(f.token.balance(&f.sponsor), sponsor_before);
    assert_eq!(f.token.balance(&f.escrow.address), escrow_before);
    assert_eq!(f.escrow.next_grant_id(), next_id_before);
}

#[test]
fn single_term_grant_completes_on_its_only_release() {
    let f = setup();
    let payout_before = f.token.balance(&f.school_payout);
    let grant_id = f.escrow.create_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &f.token.address,
        &TERM_AMOUNT,
        &1,
    );

    assert_eq!(f.escrow.locked_amount(&grant_id), TERM_AMOUNT);
    assert_eq!(f.escrow.get_grant(&grant_id).terms_total, 1);

    f.escrow.attest_term(&grant_id, &0, &None);
    f.advance(WINDOW);
    f.escrow.release_term(&grant_id, &0);

    let grant = f.escrow.get_grant(&grant_id);
    assert_eq!(grant.status, GrantStatus::Completed);
    assert_eq!(grant.next_term, 1);
    assert_eq!(
        f.token.balance(&f.school_payout),
        payout_before + TERM_AMOUNT
    );
    assert_eq!(f.token.balance(&f.escrow.address), 0);
    assert_eq!(f.escrow.locked_amount(&grant_id), 0);
}

#[test]
fn one_stroop_terms_release_exactly_one_stroop_each() {
    let f = setup();
    let amount = 1i128;
    let terms = 3u32;
    let payout_before = f.token.balance(&f.school_payout);
    let grant_id = f.escrow.create_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &f.token.address,
        &amount,
        &terms,
    );

    for term in 0..terms {
        f.escrow.attest_term(&grant_id, &term, &None);
        f.advance(WINDOW);
        f.escrow.release_term(&grant_id, &term);
        assert_eq!(
            f.escrow.get_term(&grant_id, &term).status,
            TermStatus::Released
        );
        assert_eq!(
            f.token.balance(&f.school_payout),
            payout_before + i128::from(term + 1)
        );
    }

    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Completed);
    assert_eq!(
        f.token.balance(&f.school_payout),
        payout_before + i128::from(terms)
    );
    assert_eq!(f.token.balance(&f.escrow.address), 0);
    assert_eq!(f.escrow.locked_amount(&grant_id), 0);
}

#[test]
fn identical_term_amounts_settle_their_own_share_each_term() {
    let f = setup();
    let amount = 1_234_567i128;
    let terms = 3u32;
    let total = amount * i128::from(terms);
    let payout_before = f.token.balance(&f.school_payout);
    let grant_id = f.escrow.create_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &f.token.address,
        &amount,
        &terms,
    );

    assert_eq!(f.escrow.locked_amount(&grant_id), total);

    for term in 0..terms {
        f.escrow.attest_term(&grant_id, &term, &None);
        f.advance(WINDOW + 1);
        f.escrow.release_term(&grant_id, &term);

        let settled = amount * i128::from(term + 1);
        let grant = f.escrow.get_grant(&grant_id);
        assert_eq!(grant.next_term, term + 1);
        assert_eq!(f.token.balance(&f.school_payout), payout_before + settled);
        assert_eq!(f.escrow.locked_amount(&grant_id), total - settled);
    }

    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Completed);
}

// ----- templates -----------------------------------------------------------

#[test]
fn grant_from_template_uses_stored_terms() {
    let f = setup();
    let template = f.escrow.create_template(&f.sponsor, &TERM_AMOUNT, &TERMS);
    let grant_id = f.escrow.create_grant_from_template(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &f.token.address,
        &template,
    );

    let grant = f.escrow.get_grant(&grant_id);
    assert_eq!(grant.term_amount, TERM_AMOUNT);
    assert_eq!(grant.terms_total, TERMS);
    assert_eq!(
        f.token.balance(&f.escrow.address),
        TERM_AMOUNT * i128::from(TERMS)
    );
}

#[test]
fn templates_reject_bad_input_and_unknown_ids() {
    let f = setup();
    assert!(f
        .escrow
        .try_create_template(&f.sponsor, &0, &TERMS)
        .is_err());
    assert!(f
        .escrow
        .try_create_template(&f.sponsor, &TERM_AMOUNT, &0)
        .is_err());
    assert!(f
        .escrow
        .try_create_grant_from_template(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &99,
        )
        .is_err());
}
