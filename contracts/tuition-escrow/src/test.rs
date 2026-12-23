#![cfg(test)]
// Constants group digits to mirror USDC's 7-decimal precision (50_0000000 = 50 USDC).
#![allow(clippy::inconsistent_digit_grouping)]

use super::*;
use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
use soroban_sdk::{
    testutils::{Address as _, Events as _, IssuerFlags, Ledger as _},
    token, vec, Address, Env, String,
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
        self.escrow.attest_term(&grant_id, &term);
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

    f.escrow.attest_term(&grant_id, &0);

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
        .try_attest_term(&grant_id, &2)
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
        .try_attest_term(&grant_id, &TERMS)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotFound);
}

#[test]
fn attest_rejects_double_attestation() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0);
    let err = f
        .escrow
        .try_attest_term(&grant_id, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotPending);
}

// ----- release --------------------------------------------------------------

#[test]
fn release_is_blocked_while_window_is_open() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0);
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
        .try_attest_term(&grant_id, &0)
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
    f.escrow.attest_term(&grant_id, &0);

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
    f.escrow.attest_term(&grant_id, &0);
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
    f.escrow.attest_term(&grant_id, &0);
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
    f.escrow.attest_term(&grant_id, &0);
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
    f.escrow.attest_term(&grant_id, &0);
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
    f.escrow.attest_term(&grant_id, &0);

    let err = f.escrow.try_cancel_grant(&grant_id).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::SettlementInFlight);
}

#[test]
fn cancel_is_refused_while_a_dispute_is_open() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0);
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
    f.escrow.attest_term(&grant_id, &0);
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
    f.escrow.attest_term(&grant_id, &0);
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
    f.escrow.attest_term(&a, &0);
    f.escrow.attest_term(&b, &0);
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
    f.escrow.attest_term(&due, &0);
    f.advance(WINDOW + 1);
    // Attested after the clock moved, so this one is still disputable.
    f.escrow.attest_term(&fresh, &0);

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
    f.escrow.attest_term(&due, &0);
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
    f.escrow.attest_term(&blocked, &0);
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
    f.escrow.attest_term(&healthy, &0);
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
    f.escrow.attest_term(&due, &0);
    f.advance(WINDOW + 1);
    // Attested after the clock moved, so this one is still disputable.
    f.escrow.attest_term(&fresh, &0);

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
    f.escrow.attest_term(&due, &0);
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
    f.escrow.attest_term(&blocked, &0);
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
    f.escrow.attest_term(&due, &0);
    f.advance(WINDOW + 1);
    f.escrow.attest_term(&fresh, &0);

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

// ----- emergency recovery ---------------------------------------------------

#[test]
fn propose_recovery_starts_timelock_without_moving_funds_and_emits_event() {
    let f = setup();
    let grant_id = f.create();
    let recipient = Address::generate(&f.env);
    let locked_before = f.token.balance(&f.escrow.address);

    f.escrow.propose_recovery(&grant_id, &recipient);

    assert_eq!(
        f.env
            .events()
            .all()
            .filter_by_contract(&f.escrow.address)
            .events()
            .len(),
        1,
        "propose_recovery should emit one RecoveryProposed event"
    );
    assert_eq!(f.token.balance(&f.escrow.address), locked_before);
    assert_eq!(f.token.balance(&recipient), 0);
    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Active);

    let proposal = f
        .escrow
        .get_recovery(&grant_id)
        .expect("pending recovery should be stored");
    assert_eq!(proposal.recipient, recipient);
    assert_eq!(
        proposal.execute_after,
        proposal.proposed_at + MIN_RECOVERY_DELAY
    );
}

#[test]
fn propose_recovery_enforces_minimum_delay_floor_when_dispute_window_is_short() {
    let env = Env::default();
    env.mock_all_auths();

    let registry_admin = Address::generate(&env);
    let escrow_admin = Address::generate(&env);
    let sponsor = Address::generate(&env);
    let beneficiary = Address::generate(&env);
    let institution = Address::generate(&env);
    let payout = Address::generate(&env);
    let token_admin = Address::generate(&env);

    let registry_id = env.register(InstitutionRegistry, ());
    let registry = InstitutionRegistryClient::new(&env, &registry_id);
    registry.initialize(&registry_admin);
    registry.register(
        &institution,
        &payout,
        &String::from_str(&env, "Fast Window College"),
        &String::from_str(&env, "RW"),
    );
    registry.verify(&institution);

    let escrow_id = env.register(TuitionEscrow, ());
    let escrow = TuitionEscrowClient::new(&env, &escrow_id);
    // 60-second dispute window is well below MIN_RECOVERY_DELAY.
    escrow.initialize(&escrow_admin, &registry_id, &60u64);

    let sac = env.register_stellar_asset_contract_v2(token_admin);
    let token_id = sac.address();
    token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &SPONSOR_FUNDING);

    let grant_id = escrow.create_grant(
        &sponsor,
        &beneficiary,
        &institution,
        &token_id,
        &TERM_AMOUNT,
        &TERMS,
    );
    let recipient = Address::generate(&env);
    escrow.propose_recovery(&grant_id, &recipient);

    let proposal = escrow.get_recovery(&grant_id).unwrap();
    assert_eq!(
        proposal.execute_after,
        proposal.proposed_at + MIN_RECOVERY_DELAY,
        "timelock must never drop below MIN_RECOVERY_DELAY"
    );
}

#[test]
fn propose_recovery_respects_dispute_window_longer_than_minimum() {
    let env = Env::default();
    env.mock_all_auths();

    let registry_admin = Address::generate(&env);
    let escrow_admin = Address::generate(&env);
    let sponsor = Address::generate(&env);
    let beneficiary = Address::generate(&env);
    let institution = Address::generate(&env);
    let payout = Address::generate(&env);
    let token_admin = Address::generate(&env);

    let registry_id = env.register(InstitutionRegistry, ());
    let registry = InstitutionRegistryClient::new(&env, &registry_id);
    registry.initialize(&registry_admin);
    registry.register(
        &institution,
        &payout,
        &String::from_str(&env, "Long Window College"),
        &String::from_str(&env, "KE"),
    );
    registry.verify(&institution);

    let long_window = MIN_RECOVERY_DELAY * 2;
    let escrow_id = env.register(TuitionEscrow, ());
    let escrow = TuitionEscrowClient::new(&env, &escrow_id);
    escrow.initialize(&escrow_admin, &registry_id, &long_window);

    let sac = env.register_stellar_asset_contract_v2(token_admin);
    let token_id = sac.address();
    token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &SPONSOR_FUNDING);

    let grant_id = escrow.create_grant(
        &sponsor,
        &beneficiary,
        &institution,
        &token_id,
        &TERM_AMOUNT,
        &TERMS,
    );
    let recipient = Address::generate(&env);
    escrow.propose_recovery(&grant_id, &recipient);

    let proposal = escrow.get_recovery(&grant_id).unwrap();
    assert_eq!(proposal.execute_after, proposal.proposed_at + long_window);
}

#[test]
fn propose_recovery_rejects_duplicate_self_recipient_and_inactive_grants() {
    let f = setup();
    let active = f.create();
    let cancelled = f.create();
    let completed = f.create();
    let recipient = Address::generate(&f.env);

    // Self-recipient would strand tokens inside the escrow contract.
    let err = f
        .escrow
        .try_propose_recovery(&active, &f.escrow.address)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::InvalidRecipient);

    // Unknown grant.
    let err = f
        .escrow
        .try_propose_recovery(&999, &recipient)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::GrantNotFound);

    // Duplicate proposal while one is already pending.
    f.escrow.propose_recovery(&active, &recipient);
    let err = f
        .escrow
        .try_propose_recovery(&active, &Address::generate(&f.env))
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::RecoveryAlreadyPending);

    // Cancelled grant cannot be recovered.
    f.escrow.cancel_grant(&cancelled);
    let err = f
        .escrow
        .try_propose_recovery(&cancelled, &recipient)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::GrantNotActive);

    // Completed grant cannot be recovered.
    for term in 0..TERMS {
        f.attest_and_wait(completed, term);
        f.escrow.release_term(&completed, &term);
    }
    let err = f
        .escrow
        .try_propose_recovery(&completed, &recipient)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::GrantNotActive);
}

#[test]
fn execute_recovery_enforces_timelock_boundary_and_closes_grant() {
    let f = setup();
    let grant_id = f.create();
    let recipient = Address::generate(&f.env);
    let total = TERM_AMOUNT * i128::from(TERMS);

    f.escrow.propose_recovery(&grant_id, &recipient);

    // One second before the timelock elapses must still be blocked.
    f.advance(MIN_RECOVERY_DELAY - 1);
    let err = f
        .escrow
        .try_execute_recovery(&grant_id)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::RecoveryTimelockActive);
    assert_eq!(f.token.balance(&recipient), 0);
    assert!(f.escrow.get_recovery(&grant_id).is_some());

    // Exact boundary `now == execute_after` succeeds.
    f.advance(1);
    f.escrow.execute_recovery(&grant_id);
    assert_eq!(
        f.env
            .events()
            .all()
            .filter_by_contract(&f.escrow.address)
            .events()
            .len(),
        1,
        "execute_recovery should emit one RecoveryExecuted event"
    );

    assert_eq!(f.token.balance(&recipient), total);
    assert_eq!(f.token.balance(&f.escrow.address), 0);
    assert_eq!(f.escrow.locked_amount(&grant_id), 0);
    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Recovered);
    assert_eq!(f.escrow.get_recovery(&grant_id), None);

    // A recovered grant rejects all further lifecycle actions and sweeps.
    assert_eq!(
        f.escrow
            .try_attest_term(&grant_id, &0)
            .err()
            .unwrap()
            .unwrap(),
        EscrowError::GrantNotActive
    );
    assert_eq!(
        f.escrow.try_cancel_grant(&grant_id).err().unwrap().unwrap(),
        EscrowError::GrantNotActive
    );
    assert_eq!(
        f.escrow
            .try_propose_recovery(&grant_id, &recipient)
            .err()
            .unwrap()
            .unwrap(),
        EscrowError::GrantNotActive
    );
    assert_eq!(
        f.escrow
            .try_execute_recovery(&grant_id)
            .err()
            .unwrap()
            .unwrap(),
        EscrowError::GrantNotActive
    );
    assert_eq!(f.escrow.settleable(&vec![&f.env, grant_id]).len(), 0);
    assert_eq!(f.escrow.sweep(&vec![&f.env, grant_id]), 0);
}

#[test]
fn execute_recovery_rejects_missing_proposal_and_unknown_grant() {
    let f = setup();
    let grant_id = f.create();

    let err = f
        .escrow
        .try_execute_recovery(&grant_id)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::NoPendingRecovery);

    let err = f.escrow.try_execute_recovery(&999).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::GrantNotFound);
}

#[test]
fn sponsor_can_object_and_cancel_a_pending_recovery() {
    let f = setup();
    let grant_id = f.create();
    let recipient = Address::generate(&f.env);

    f.escrow.propose_recovery(&grant_id, &recipient);
    f.advance(MIN_RECOVERY_DELAY / 2);

    // Sponsor objects during the timelock window.
    f.escrow.cancel_recovery(&grant_id, &f.sponsor);
    assert_eq!(
        f.env
            .events()
            .all()
            .filter_by_contract(&f.escrow.address)
            .events()
            .len(),
        1,
        "cancel_recovery should emit one RecoveryCancelled event"
    );
    assert_eq!(f.escrow.get_recovery(&grant_id), None);

    // Even after the original timelock elapses, execution is blocked.
    f.advance(MIN_RECOVERY_DELAY);
    let err = f
        .escrow
        .try_execute_recovery(&grant_id)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::NoPendingRecovery);
    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Active);
    assert_eq!(f.token.balance(&recipient), 0);

    // A later proposal must start a fresh full timelock from the new timestamp.
    let new_recipient = Address::generate(&f.env);
    let re_proposed_at = f.env.ledger().timestamp();
    f.escrow.propose_recovery(&grant_id, &new_recipient);
    let proposal = f.escrow.get_recovery(&grant_id).unwrap();
    assert_eq!(proposal.recipient, new_recipient);
    assert_eq!(proposal.execute_after, re_proposed_at + MIN_RECOVERY_DELAY);
}

#[test]
fn admin_can_withdraw_a_pending_recovery() {
    let f = setup();
    let grant_id = f.create();
    let recipient = Address::generate(&f.env);

    f.escrow.propose_recovery(&grant_id, &recipient);
    f.escrow.cancel_recovery(&grant_id, &f.escrow_admin);

    assert_eq!(f.escrow.get_recovery(&grant_id), None);
    let err = f
        .escrow
        .try_execute_recovery(&grant_id)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::NoPendingRecovery);
}

#[test]
fn cancel_recovery_rejects_unauthorized_callers_and_missing_proposals() {
    let f = setup();
    let grant_id = f.create();
    let recipient = Address::generate(&f.env);
    let stranger = Address::generate(&f.env);

    f.escrow.propose_recovery(&grant_id, &recipient);

    for unauthorized in [&f.institution, &f.beneficiary, &stranger] {
        let err = f
            .escrow
            .try_cancel_recovery(&grant_id, unauthorized)
            .err()
            .unwrap()
            .unwrap();
        assert_eq!(err, EscrowError::Unauthorized);
    }
    // Proposal remains untouched after rejected attempts.
    assert!(f.escrow.get_recovery(&grant_id).is_some());

    // Cancelling when nothing is pending fails with NoPendingRecovery.
    f.escrow.cancel_recovery(&grant_id, &f.sponsor);
    let err = f
        .escrow
        .try_cancel_recovery(&grant_id, &f.escrow_admin)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::NoPendingRecovery);

    // Unknown grant fails with GrantNotFound.
    let err = f
        .escrow
        .try_cancel_recovery(&999, &f.escrow_admin)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::GrantNotFound);
}

/// Real-world scenario: a regulated asset (`AUTH_REVOCABLE`, like USDC on
/// Stellar) freezes the sponsor's account, so `cancel_grant` cannot refund to
/// `grant.sponsor`. Admin schedules recovery to an unfrozen fallback address
/// and executes after the timelock elapses.
#[test]
fn recovery_unwedges_grant_with_frozen_sponsor_token_account() {
    let f = setup();
    let regulated_issuer = Address::generate(&f.env);
    let sac = f.env.register_stellar_asset_contract_v2(regulated_issuer);
    sac.issuer().set_flag(IssuerFlags::RevocableFlag);
    let token_id = sac.address();
    let sac_admin = token::StellarAssetClient::new(&f.env, &token_id);
    let tok = token::TokenClient::new(&f.env, &token_id);
    sac_admin.mint(&f.sponsor, &SPONSOR_FUNDING);

    let grant_id = f.escrow.create_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &token_id,
        &TERM_AMOUNT,
        &TERMS,
    );
    // Settle term 0 normally; 3 terms remain locked in escrow.
    f.attest_and_wait(grant_id, 0);
    f.escrow.release_term(&grant_id, &0);

    // Token issuer freezes the sponsor's trustline/authorization.
    sac_admin.set_authorized(&f.sponsor, &false);

    // Normal sponsor cancellation now traps because transfer to sponsor fails.
    assert!(f.escrow.try_cancel_grant(&grant_id).is_err());

    let fallback = Address::generate(&f.env);
    f.escrow.propose_recovery(&grant_id, &fallback);
    f.advance(MIN_RECOVERY_DELAY);
    f.escrow.execute_recovery(&grant_id);

    let remaining = TERM_AMOUNT * i128::from(TERMS - 1);
    assert_eq!(tok.balance(&fallback), remaining);
    assert_eq!(tok.balance(&f.escrow.address), 0);
    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Recovered);
    assert_eq!(f.escrow.locked_amount(&grant_id), 0);
}

/// Real-world scenario: an institution attests a term, the dispute window
/// closes, and then the institution is suspended before release runs.
/// `release_term` traps, `dispute_term` rejects (`DisputeWindowClosed`), and
/// `cancel_grant` rejects (`SettlementInFlight`). Recovery unwinds it.
#[test]
fn recovery_unwedges_attested_term_of_suspended_institution_after_window() {
    let f = setup();
    let grant_id = f.create();
    let sponsor_after_fund = f.token.balance(&f.sponsor);

    f.attest_and_wait(grant_id, 0);
    f.registry.suspend(&f.institution);

    // Confirm every standard exit is blocked.
    assert!(f.escrow.try_release_term(&grant_id, &0).is_err());
    assert_eq!(
        f.escrow
            .try_dispute_term(&grant_id, &0)
            .err()
            .unwrap()
            .unwrap(),
        EscrowError::DisputeWindowClosed
    );
    assert_eq!(
        f.escrow.try_cancel_grant(&grant_id).err().unwrap().unwrap(),
        EscrowError::SettlementInFlight
    );

    // Admin schedules recovery back to sponsor and executes after timelock.
    f.escrow.propose_recovery(&grant_id, &f.sponsor);
    f.advance(MIN_RECOVERY_DELAY);
    f.escrow.execute_recovery(&grant_id);

    let total = TERM_AMOUNT * i128::from(TERMS);
    assert_eq!(f.token.balance(&f.sponsor), sponsor_after_fund + total);
    assert_eq!(f.token.balance(&f.escrow.address), 0);
    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Recovered);
}

/// If a term settles while a recovery is pending, `execute_recovery` must
/// compute the remaining liability at execution time so it never pulls funds
/// belonging to another grant in the same escrow contract.
#[test]
fn execute_recovery_pays_only_remaining_liability_and_isolates_other_grants() {
    let f = setup();
    let grant_a = f.create();
    let grant_b = f.create();
    let recipient = Address::generate(&f.env);

    // Propose recovery on grant_a while all 4 terms are locked.
    f.escrow.propose_recovery(&grant_a, &recipient);

    // During the timelock, term 0 of grant_a settles normally.
    f.escrow.attest_term(&grant_a, &0);
    f.advance(WINDOW + 1);
    f.escrow.release_term(&grant_a, &0);

    // Now the recovery timelock has also elapsed; execute recovery on grant_a.
    f.escrow.execute_recovery(&grant_a);

    assert_eq!(
        f.token.balance(&recipient),
        TERM_AMOUNT * i128::from(TERMS - 1),
        "only the 3 unsettled terms should be recovered"
    );
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
    assert_eq!(
        f.token.balance(&f.escrow.address),
        TERM_AMOUNT * i128::from(TERMS),
        "grant_b's escrowed balance must remain intact"
    );
    assert_eq!(
        f.escrow.locked_amount(&grant_b),
        TERM_AMOUNT * i128::from(TERMS)
    );
}

#[test]
fn closing_grant_during_timelock_clears_pending_recovery() {
    let f = setup();
    let grant_cancel = f.create();
    let grant_complete = f.create();
    let recipient = Address::generate(&f.env);

    // Path A: sponsor cancels grant during the timelock.
    f.escrow.propose_recovery(&grant_cancel, &recipient);
    f.escrow.cancel_grant(&grant_cancel);
    assert_eq!(f.escrow.get_recovery(&grant_cancel), None);
    f.advance(MIN_RECOVERY_DELAY);
    assert_eq!(
        f.escrow
            .try_execute_recovery(&grant_cancel)
            .err()
            .unwrap()
            .unwrap(),
        EscrowError::GrantNotActive
    );

    // Path B: grant completes normally during the timelock.
    for term in 0..TERMS - 1 {
        f.attest_and_wait(grant_complete, term);
        f.escrow.release_term(&grant_complete, &term);
    }
    f.escrow.propose_recovery(&grant_complete, &recipient);
    f.attest_and_wait(grant_complete, TERMS - 1);
    f.escrow.release_term(&grant_complete, &(TERMS - 1));
    assert_eq!(f.escrow.get_recovery(&grant_complete), None);
    assert_eq!(
        f.escrow
            .try_execute_recovery(&grant_complete)
            .err()
            .unwrap()
            .unwrap(),
        EscrowError::GrantNotActive
    );
}

#[test]
fn get_recovery_returns_none_when_no_proposal_exists() {
    let f = setup();
    let grant_id = f.create();
    assert_eq!(f.escrow.get_recovery(&grant_id), None);
    assert_eq!(f.escrow.get_recovery(&999), None);
}

#[test]
#[should_panic]
fn propose_recovery_requires_admin_signature() {
    let f = setup();
    let grant_id = f.create();
    let recipient = Address::generate(&f.env);
    f.env.set_auths(&[]);
    f.escrow.propose_recovery(&grant_id, &recipient);
}

#[test]
#[should_panic]
fn execute_recovery_requires_admin_signature() {
    let f = setup();
    let grant_id = f.create();
    let recipient = Address::generate(&f.env);
    f.escrow.propose_recovery(&grant_id, &recipient);
    f.advance(MIN_RECOVERY_DELAY);
    f.env.set_auths(&[]);
    f.escrow.execute_recovery(&grant_id);
}

#[test]
#[should_panic]
fn cancel_recovery_requires_caller_signature() {
    let f = setup();
    let grant_id = f.create();
    let recipient = Address::generate(&f.env);
    f.escrow.propose_recovery(&grant_id, &recipient);
    f.env.set_auths(&[]);
    f.escrow.cancel_recovery(&grant_id, &f.sponsor);
}
