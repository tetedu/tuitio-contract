#![cfg(test)]
// Constants group digits to mirror USDC's 7-decimal precision (50_0000000 = 50 USDC).
#![allow(clippy::inconsistent_digit_grouping)]

use super::*;
use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
use soroban_sdk::{
    testutils::{Address as _, Events as _, Ledger as _},
    token, vec, Address, Env, Event, String,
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
    escrow.allow_token(&token_id);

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

// ----- multiple grants and indexes ------------------------------------------

#[test]
fn multiple_grants_between_the_same_pair_are_independent() {
    let f = setup();
    let first = f.create();
    let second = f.create();
    assert_eq!(first, 0);
    assert_eq!(second, 1);

    // Both grants are visible from both indexes, in creation order.
    assert_eq!(
        f.escrow.grants_by_sponsor(&f.sponsor),
        vec![&f.env, first, second]
    );
    assert_eq!(
        f.escrow.grants_by_institution(&f.institution),
        vec![&f.env, first, second]
    );

    // Settle a term on the first grant only.
    f.escrow.attest_term(&first, &0);
    f.escrow.dispute_term(&first, &0);
    f.escrow.resolve_dispute(&first, &0, &false);

    let g1 = f.escrow.get_grant(&first);
    let g2 = f.escrow.get_grant(&second);
    assert_eq!(g1.next_term, 1);
    assert_eq!(g2.next_term, 0);
    assert_eq!(f.escrow.get_term(&first, &0).status, TermStatus::Refunded);
    assert_eq!(f.escrow.get_term(&second, &0).status, TermStatus::Pending);
    assert_eq!(f.escrow.locked_amount(&first), TERM_AMOUNT * 3);
    assert_eq!(f.escrow.locked_amount(&second), TERM_AMOUNT * 4);

    // Release a term on the second grant; the first grant must not move.
    f.attest_and_wait(second, 0);
    f.escrow.release_term(&second, &0);
    assert_eq!(f.escrow.get_grant(&first).next_term, 1);
    assert_eq!(f.escrow.get_grant(&second).next_term, 1);
    assert_eq!(f.escrow.get_term(&first, &0).status, TermStatus::Refunded);
    assert_eq!(f.escrow.get_term(&second, &0).status, TermStatus::Released);
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);

    // Cancelling the first grant refunds only its unsettled terms.
    let balance_before = f.token.balance(&f.sponsor);
    f.escrow.cancel_grant(&first);
    assert_eq!(
        f.token.balance(&f.sponsor),
        balance_before + TERM_AMOUNT * 3
    );
    assert_eq!(f.escrow.get_grant(&first).status, GrantStatus::Cancelled);
    assert_eq!(f.escrow.get_grant(&second).status, GrantStatus::Active);
    assert_eq!(f.escrow.locked_amount(&second), TERM_AMOUNT * 3);
}

#[test]
fn indexes_track_all_grants_across_sponsors_and_institutions() {
    let f = setup();

    // A second verified institution.
    let other_school = Address::generate(&f.env);
    let other_payout = Address::generate(&f.env);
    f.registry.register(
        &other_school,
        &other_payout,
        &String::from_str(&f.env, "Second College"),
        &String::from_str(&f.env, "NG"),
    );
    f.registry.verify(&other_school);

    // A second funded sponsor.
    let other_sponsor = Address::generate(&f.env);
    let token_admin = Address::generate(&f.env);
    let sac = f.env.register_stellar_asset_contract_v2(token_admin);
    let extra_token = sac.address();
    f.escrow.allow_token(&extra_token);
    token::StellarAssetClient::new(&f.env, &extra_token).mint(&other_sponsor, &SPONSOR_FUNDING);

    let a = f.create();
    let b = f.escrow.create_grant(
        &f.sponsor,
        &f.beneficiary,
        &other_school,
        &f.token.address,
        &TERM_AMOUNT,
        &TERMS,
    );
    let c = f.escrow.create_grant(
        &other_sponsor,
        &f.beneficiary,
        &f.institution,
        &extra_token,
        &TERM_AMOUNT,
        &TERMS,
    );
    let d = f.escrow.create_grant(
        &other_sponsor,
        &f.beneficiary,
        &other_school,
        &extra_token,
        &TERM_AMOUNT,
        &TERMS,
    );

    assert_eq!(f.escrow.grants_by_sponsor(&f.sponsor), vec![&f.env, a, b]);
    assert_eq!(
        f.escrow.grants_by_sponsor(&other_sponsor),
        vec![&f.env, c, d]
    );
    assert_eq!(
        f.escrow.grants_by_institution(&f.institution),
        vec![&f.env, a, c]
    );
    assert_eq!(
        f.escrow.grants_by_institution(&other_school),
        vec![&f.env, b, d]
    );

    // An address with no grants has an empty index.
    let stranger = Address::generate(&f.env);
    assert_eq!(f.escrow.grants_by_sponsor(&stranger).len(), 0);
    assert_eq!(f.escrow.grants_by_institution(&stranger).len(), 0);
}

// ----- suspension cascade ---------------------------------------------------

#[test]
fn suspending_an_institution_affects_all_its_active_grants() {
    let f = setup();

    // Grant already paid: term 0 is released.
    let released = f.create();
    f.attest_and_wait(released, 0);
    f.escrow.release_term(&released, &0);
    let payout_before = f.token.balance(&f.school_payout);

    // Grant with an open dispute on term 0.
    let disputed = f.create();
    f.escrow.attest_term(&disputed, &0);
    f.escrow.dispute_term(&disputed, &0);

    // Grant with a fresh, unattested term.
    let fresh = f.create();

    // Grant with an attested term still in its dispute window.
    let attested = f.create();
    f.escrow.attest_term(&attested, &0);

    f.registry.suspend(&f.institution);

    // The registry's suspension event is the head of the cascade.
    assert_eq!(
        f.env
            .events()
            .all()
            .filter_by_contract(&f.registry.address)
            .events()
            .len(),
        1,
        "suspend emits institution_suspended"
    );

    // New attestations are rejected on every active grant.
    for (grant, term) in [(released, 1u32), (disputed, 0), (fresh, 0), (attested, 1)] {
        let err = f
            .escrow
            .try_attest_term(&grant, &term)
            .err()
            .unwrap()
            .unwrap();
        assert_eq!(err, EscrowError::InstitutionNotVerified);
    }

    // Existing disputes stay active and can still be resolved by refund.
    assert_eq!(
        f.escrow.get_term(&disputed, &0).status,
        TermStatus::Disputed
    );
    assert_eq!(f.escrow.get_grant(&disputed).status, GrantStatus::Active);
    assert_eq!(f.escrow.get_grant(&disputed).next_term, 0);

    let sponsor_before = f.token.balance(&f.sponsor);
    f.escrow.resolve_dispute(&disputed, &0, &false);

    // The resolution publishes its own events on top of the suspension.
    let resolution_events = f.env.events().all().filter_by_contract(&f.escrow.address);
    assert_eq!(
        resolution_events,
        [
            crate::events::TermRefunded {
                grant_id: disputed,
                term_index: 0,
                sponsor: f.sponsor.clone(),
                amount: TERM_AMOUNT,
            }
            .to_xdr(&f.env, &f.escrow.address),
            crate::events::DisputeResolved {
                grant_id: disputed,
                term_index: 0,
                released: false,
                amount: TERM_AMOUNT,
            }
            .to_xdr(&f.env, &f.escrow.address),
        ]
    );

    assert_eq!(f.token.balance(&f.sponsor), sponsor_before + TERM_AMOUNT);
    assert_eq!(
        f.escrow.get_term(&disputed, &0).status,
        TermStatus::Refunded
    );
    assert_eq!(f.escrow.get_grant(&disputed).next_term, 1);

    // A pending grant can still be cancelled while the school is suspended.
    f.escrow.cancel_grant(&fresh);
    let cancel_events = f.env.events().all().filter_by_contract(&f.escrow.address);
    assert_eq!(
        cancel_events,
        [crate::events::GrantCancelled {
            grant_id: fresh,
            sponsor: f.sponsor.clone(),
            terms_refunded: TERMS,
            amount_refunded: TERM_AMOUNT * i128::from(TERMS),
        }
        .to_xdr(&f.env, &f.escrow.address)]
    );

    // Released funds are untouched, and the released term stays Released.
    assert_eq!(f.token.balance(&f.school_payout), payout_before);
    assert_eq!(
        f.escrow.get_term(&released, &0).status,
        TermStatus::Released
    );
    assert_eq!(f.escrow.get_grant(&released).next_term, 1);
}

// ----- negative state-transition suite --------------------------------------

#[test]
fn negative_attest_transitions_return_specific_errors() {
    let f = setup();

    let err = f.escrow.try_attest_term(&999, &0).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::GrantNotFound);

    let grant = f.create();
    let err = f
        .escrow
        .try_attest_term(&grant, &TERMS)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotFound);

    let err = f.escrow.try_attest_term(&grant, &1).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::OutOfOrderTerm);

    f.escrow.attest_term(&grant, &0);
    let err = f.escrow.try_attest_term(&grant, &0).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::TermNotPending);

    // Attesting a term that is currently disputed.
    f.escrow.dispute_term(&grant, &0);
    let err = f.escrow.try_attest_term(&grant, &0).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::TermNotPending);

    // Attesting a term that has already been refunded.
    f.escrow.resolve_dispute(&grant, &0, &false);
    let err = f.escrow.try_attest_term(&grant, &0).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::OutOfOrderTerm);

    // Attesting an already-released term on a still-active grant.
    let released = f.create();
    f.attest_and_wait(released, 0);
    f.escrow.release_term(&released, &0);
    let err = f
        .escrow
        .try_attest_term(&released, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::OutOfOrderTerm);

    // Attesting any term on a cancelled or completed grant.
    let cancelled = f.create();
    f.escrow.cancel_grant(&cancelled);
    let err = f
        .escrow
        .try_attest_term(&cancelled, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::GrantNotActive);

    let completed = f.create();
    for term in 0..TERMS {
        f.attest_and_wait(completed, term);
        f.escrow.release_term(&completed, &term);
    }
    let err = f
        .escrow
        .try_attest_term(&completed, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::GrantNotActive);
}

#[test]
fn negative_release_transitions_return_specific_errors() {
    let f = setup();

    let err = f.escrow.try_release_term(&999, &0).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::GrantNotFound);

    let grant = f.create();
    let err = f
        .escrow
        .try_release_term(&grant, &TERMS)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotFound);

    // Pending term.
    let err = f
        .escrow
        .try_release_term(&grant, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotAttested);

    // Attested, window still open.
    f.escrow.attest_term(&grant, &0);
    let err = f
        .escrow
        .try_release_term(&grant, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::DisputeWindowOpen);

    // Disputed term cannot be released.
    f.escrow.dispute_term(&grant, &0);
    f.advance(WINDOW + 1);
    let err = f
        .escrow
        .try_release_term(&grant, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotAttested);

    // Already-released term cannot be released again.
    let twice = f.create();
    f.attest_and_wait(twice, 0);
    f.escrow.release_term(&twice, &0);
    let err = f
        .escrow
        .try_release_term(&twice, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotAttested);

    // Cancelled and completed grants.
    let cancelled = f.create();
    f.escrow.cancel_grant(&cancelled);
    let err = f
        .escrow
        .try_release_term(&cancelled, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::GrantNotActive);

    let completed = f.create();
    for term in 0..TERMS {
        f.attest_and_wait(completed, term);
        f.escrow.release_term(&completed, &term);
    }
    let err = f
        .escrow
        .try_release_term(&completed, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::GrantNotActive);
}

#[test]
fn negative_dispute_transitions_return_specific_errors() {
    let f = setup();

    let err = f.escrow.try_dispute_term(&999, &0).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::GrantNotFound);

    let grant = f.create();
    let err = f
        .escrow
        .try_dispute_term(&grant, &TERMS)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotFound);

    // Pending.
    let err = f
        .escrow
        .try_dispute_term(&grant, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotAttested);

    // Window closed.
    f.escrow.attest_term(&grant, &0);
    f.advance(WINDOW + 1);
    let err = f
        .escrow
        .try_dispute_term(&grant, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::DisputeWindowClosed);

    // Already disputed.
    let open = f.create();
    f.escrow.attest_term(&open, &0);
    f.escrow.dispute_term(&open, &0);
    let err = f.escrow.try_dispute_term(&open, &0).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::TermNotAttested);

    // Already released.
    let released = f.create();
    f.attest_and_wait(released, 0);
    f.escrow.release_term(&released, &0);
    let err = f
        .escrow
        .try_dispute_term(&released, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotAttested);

    // Cancelled and completed grants.
    let cancelled = f.create();
    f.escrow.cancel_grant(&cancelled);
    let err = f
        .escrow
        .try_dispute_term(&cancelled, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::GrantNotActive);

    let completed = f.create();
    for term in 0..TERMS {
        f.attest_and_wait(completed, term);
        f.escrow.release_term(&completed, &term);
    }
    let err = f
        .escrow
        .try_dispute_term(&completed, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::GrantNotActive);
}

#[test]
fn negative_resolve_transitions_return_specific_errors() {
    let f = setup();

    let err = f
        .escrow
        .try_resolve_dispute(&999, &0, &true)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::GrantNotFound);

    let grant = f.create();
    let err = f
        .escrow
        .try_resolve_dispute(&grant, &TERMS, &true)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotFound);

    // Pending, attested, released and refunded terms are not disputed.
    let err = f
        .escrow
        .try_resolve_dispute(&grant, &0, &true)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotDisputed);

    f.escrow.attest_term(&grant, &0);
    let err = f
        .escrow
        .try_resolve_dispute(&grant, &0, &true)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotDisputed);

    f.escrow.dispute_term(&grant, &0);
    f.escrow.resolve_dispute(&grant, &0, &false);
    let err = f
        .escrow
        .try_resolve_dispute(&grant, &0, &false)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotDisputed);

    let released = f.create();
    f.attest_and_wait(released, 0);
    f.escrow.release_term(&released, &0);
    let err = f
        .escrow
        .try_resolve_dispute(&released, &0, &true)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotDisputed);

    // Cancelled and completed grants.
    let cancelled = f.create();
    f.escrow.cancel_grant(&cancelled);
    let err = f
        .escrow
        .try_resolve_dispute(&cancelled, &0, &true)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::GrantNotActive);

    let completed = f.create();
    for term in 0..TERMS {
        f.attest_and_wait(completed, term);
        f.escrow.release_term(&completed, &term);
    }
    let err = f
        .escrow
        .try_resolve_dispute(&completed, &0, &true)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::GrantNotActive);
}

#[test]
fn negative_cancel_and_view_transitions_return_specific_errors() {
    let f = setup();

    let err = f.escrow.try_cancel_grant(&999).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::GrantNotFound);

    // Cancelled twice, and completed grants.
    let cancelled = f.create();
    f.escrow.cancel_grant(&cancelled);
    let err = f
        .escrow
        .try_cancel_grant(&cancelled)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::GrantNotActive);

    let completed = f.create();
    for term in 0..TERMS {
        f.attest_and_wait(completed, term);
        f.escrow.release_term(&completed, &term);
    }
    let err = f
        .escrow
        .try_cancel_grant(&completed)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::GrantNotActive);

    // Attested and disputed terms block cancellation.
    let attested = f.create();
    f.escrow.attest_term(&attested, &0);
    let err = f.escrow.try_cancel_grant(&attested).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::SettlementInFlight);

    f.escrow.dispute_term(&attested, &0);
    let err = f.escrow.try_cancel_grant(&attested).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::SettlementInFlight);

    // Out-of-range term reads.
    let err = f
        .escrow
        .try_get_term(&attested, &TERMS)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotFound);

    // Uninitialised escrow rejects every configuration-gated entry point.
    let env = Env::default();
    env.mock_all_auths();
    let uninit = TuitionEscrowClient::new(&env, &env.register(TuitionEscrow, ()));
    let sponsor = Address::generate(&env);
    let beneficiary = Address::generate(&env);
    let institution = Address::generate(&env);
    let token = Address::generate(&env);

    assert_eq!(
        uninit.try_get_config().err().unwrap().unwrap(),
        EscrowError::NotInitialized
    );
    assert_eq!(
        uninit.try_allow_token(&token).err().unwrap().unwrap(),
        EscrowError::NotInitialized
    );
    assert_eq!(
        uninit
            .try_create_grant(
                &sponsor,
                &beneficiary,
                &institution,
                &token,
                &TERM_AMOUNT,
                &TERMS,
            )
            .err()
            .unwrap()
            .unwrap(),
        EscrowError::NotInitialized
    );
    assert_eq!(
        uninit.try_attest_term(&0, &0).err().unwrap().unwrap(),
        EscrowError::NotInitialized
    );
    assert_eq!(
        uninit.try_sweep(&vec![&env]).err().unwrap().unwrap(),
        EscrowError::NotInitialized
    );
    assert_eq!(
        uninit.try_settleable(&vec![&env]).err().unwrap().unwrap(),
        EscrowError::NotInitialized
    );
}

// ----- token allowlist ------------------------------------------------------

#[test]
fn create_grant_rejects_unlisted_token() {
    let f = setup();
    let token_admin = Address::generate(&f.env);
    let sac = f.env.register_stellar_asset_contract_v2(token_admin);
    let rogue = sac.address();
    token::StellarAssetClient::new(&f.env, &rogue).mint(&f.sponsor, &SPONSOR_FUNDING);

    assert!(!f.escrow.is_token_allowed(&rogue));

    let err = f
        .escrow
        .try_create_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &rogue,
            &TERM_AMOUNT,
            &TERMS,
        )
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TokenNotAllowed);
    // No funds moved.
    assert_eq!(f.token.balance(&f.sponsor), SPONSOR_FUNDING);
    assert_eq!(f.escrow.next_grant_id(), 0);
    assert_eq!(f.escrow.grants_by_sponsor(&f.sponsor).len(), 0);
}

#[test]
fn admin_can_allow_and_remove_tokens() {
    let f = setup();
    assert!(f.escrow.is_token_allowed(&f.token.address));

    let new_token = Address::generate(&f.env);
    assert!(!f.escrow.is_token_allowed(&new_token));

    f.escrow.allow_token(&new_token);
    assert_eq!(
        f.env.events().all().filter_by_contract(&f.escrow.address),
        [crate::events::TokenAllowed {
            token: new_token.clone(),
        }
        .to_xdr(&f.env, &f.escrow.address)]
    );
    assert!(f.escrow.is_token_allowed(&new_token));

    // Allowing twice is idempotent and emits no second event.
    f.escrow.allow_token(&new_token);
    assert_eq!(
        f.env
            .events()
            .all()
            .filter_by_contract(&f.escrow.address)
            .events()
            .len(),
        0
    );

    f.escrow.remove_token(&new_token);
    assert_eq!(
        f.env.events().all().filter_by_contract(&f.escrow.address),
        [crate::events::TokenRemoved {
            token: new_token.clone(),
        }
        .to_xdr(&f.env, &f.escrow.address)]
    );
    assert!(!f.escrow.is_token_allowed(&new_token));

    // Removing again is idempotent and emits nothing.
    f.escrow.remove_token(&new_token);
    assert_eq!(
        f.env
            .events()
            .all()
            .filter_by_contract(&f.escrow.address)
            .events()
            .len(),
        0
    );
}

#[test]
fn removing_a_token_blocks_new_grants_but_not_existing_ones() {
    let f = setup();
    let grant = f.create();

    f.escrow.remove_token(&f.token.address);

    let err = f
        .escrow
        .try_create_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &TERM_AMOUNT,
            &TERMS,
        )
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TokenNotAllowed);

    // The grant created before removal still settles normally.
    f.attest_and_wait(grant, 0);
    f.escrow.release_term(&grant, &0);
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
}

#[test]
#[should_panic]
fn allow_token_requires_the_admin_signature() {
    let f = setup();
    let new_token = Address::generate(&f.env);
    f.env.set_auths(&[]);
    f.escrow.allow_token(&new_token);
}

#[test]
#[should_panic]
fn remove_token_requires_the_admin_signature() {
    let f = setup();
    f.env.set_auths(&[]);
    f.escrow.remove_token(&f.token.address);
}
