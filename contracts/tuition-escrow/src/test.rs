#![cfg(test)]
// Constants group digits to mirror USDC's 7-decimal precision (50_0000000 = 50 USDC).
#![allow(clippy::inconsistent_digit_grouping)]

use super::*;
use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
use soroban_sdk::{
    contract, contractimpl, symbol_short,
    testutils::{
        storage::Persistent as _, Address as _, Events as _, Ledger as _, MockAuth, MockAuthInvoke,
    },
    token, vec, Address, BytesN, Env, Event, IntoVal, String, Val,
};
use std::println;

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
    // The registry only accepts reputation reports from the escrow it knows.
    registry.set_escrow(&escrow_id);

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
    registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
    registry.begin_verification(&institution);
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
        self.create_with_window(None)
    }

    /// Replace the blanket auth mock with a signature from `signer` only.
    fn sign_only(&self, signer: &Address, fn_name: &'static str, args: Vec<Val>) {
        self.env.mock_auths(&[MockAuth {
            address: signer,
            invoke: &MockAuthInvoke {
                contract: &self.escrow.address,
                fn_name,
                args,
                sub_invokes: &[],
            },
        }]);
    }

    fn create_with_window(&self, dispute_window: Option<u64>) -> u64 {
        self.escrow.create_grant(
            &self.sponsor,
            &self.beneficiary,
            &self.institution,
            &self.token.address,
            &TERM_AMOUNT,
            &TERMS,
            &dispute_window,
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

    fn set_reentrancy_guard(&self, locked: bool) {
        self.env.as_contract(&self.escrow.address, || {
            if locked {
                self.env
                    .storage()
                    .temporary()
                    .set(&DataKey::ReentrancyGuard, &true);
            } else {
                self.env
                    .storage()
                    .temporary()
                    .remove(&DataKey::ReentrancyGuard);
            }
        });
    }

    fn reentrancy_guard_set(&self) -> bool {
        self.env.as_contract(&self.escrow.address, || {
            self.env
                .storage()
                .temporary()
                .has(&DataKey::ReentrancyGuard)
        })
    }
}

fn count_persistent_entries_for(env: &Env, contract: &Address) -> usize {
    let address: soroban_sdk::xdr::ScAddress = contract.into();
    let mut count = 0;
    for entry in env.host().get_stored_entries().unwrap() {
        let (_, Some((ledger_entry, _))) = entry else {
            continue;
        };
        let soroban_sdk::xdr::LedgerEntry {
            data:
                soroban_sdk::xdr::LedgerEntryData::ContractData(soroban_sdk::xdr::ContractDataEntry {
                    contract: ref entry_contract,
                    durability: soroban_sdk::xdr::ContractDataDurability::Persistent,
                    ..
                }),
            ..
        } = *ledger_entry
        else {
            continue;
        };
        if entry_contract == &address {
            count += 1;
        }
    }
    count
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
    f.escrow.allow_token(&second_token_id);
    let second_grant = f.escrow.create_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &second_token_id,
        &TERM_AMOUNT,
        &TERMS,
        &None,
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
            &None,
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
            &None,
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
                &None,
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
            &None,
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

#[test]
fn grant_creation_rate_limit_is_per_sponsor_and_resets_at_window_boundary() {
    let f = setup();
    f.escrow.set_grant_rate_limit(&1, &5);
    let initial_sequence = f.env.ledger().sequence();
    let next_window = (initial_sequence / 5 + 1) * 5;

    assert_eq!(
        f.escrow.create_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &TERM_AMOUNT,
            &1,
            &None,
        ),
        0
    );

    let other_sponsor = Address::generate(&f.env);
    token::StellarAssetClient::new(&f.env, &f.token.address).mint(&other_sponsor, &SPONSOR_FUNDING);
    assert_eq!(
        f.escrow.create_grant(
            &other_sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &TERM_AMOUNT,
            &1,
            &None,
        ),
        1
    );

    let sponsor_balance = f.token.balance(&f.sponsor);
    f.env
        .ledger()
        .with_mut(|ledger| ledger.sequence_number = next_window - 1);
    let err = f
        .escrow
        .try_create_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &TERM_AMOUNT,
            &1,
            &None,
        )
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::RateLimitExceeded);
    assert_eq!(f.escrow.next_grant_id(), 2);
    assert_eq!(f.escrow.beneficiary_grants(&f.beneficiary).len(), 2);
    assert_eq!(
        f.escrow.try_get_grant(&2).err().unwrap().unwrap(),
        EscrowError::GrantNotFound
    );
    assert_eq!(f.token.balance(&f.sponsor), sponsor_balance);

    f.env
        .ledger()
        .with_mut(|ledger| ledger.sequence_number = next_window);
    assert_eq!(
        f.escrow.create_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &TERM_AMOUNT,
            &1,
            &None,
        ),
        2
    );
}

#[test]
fn grant_rate_limit_defaults_are_validated_and_admin_updates_start_a_new_generation() {
    let f = setup();
    let defaults = f.escrow.get_grant_rate_limit();
    assert_eq!(defaults.max_grants, 10);
    assert_eq!(defaults.window_ledgers, 17_280);
    assert_eq!(f.create(), 0);

    assert_eq!(
        f.escrow
            .try_set_grant_rate_limit(&0, &5)
            .err()
            .unwrap()
            .unwrap(),
        EscrowError::InvalidRateLimit
    );
    assert_eq!(
        f.escrow
            .try_set_grant_rate_limit(&5, &0)
            .err()
            .unwrap()
            .unwrap(),
        EscrowError::InvalidRateLimit
    );

    f.escrow.set_grant_rate_limit(&1, &25);
    let updated = f.escrow.get_grant_rate_limit();
    assert_eq!(updated.max_grants, 1);
    assert_eq!(updated.window_ledgers, 25);
    assert_eq!(updated.generation, defaults.generation + 1);
    assert_eq!(f.create(), 1);
    assert_eq!(
        f.escrow
            .try_create_grant(
                &f.sponsor,
                &f.beneficiary,
                &f.institution,
                &f.token.address,
                &TERM_AMOUNT,
                &TERMS,
                &None,
            )
            .err()
            .unwrap()
            .unwrap(),
        EscrowError::RateLimitExceeded
    );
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
        &None,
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
    for id in 0..=MAX_SWEEP as u64 {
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
    assert_eq!(config.max_batch_size, MAX_SWEEP);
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

// ----- term counts ----------------------------------------------------------

#[test]
fn term_counts_on_fresh_grant_are_all_pending() {
    let f = setup();
    let grant_id = f.create();

    assert_eq!(
        f.escrow.term_counts(&grant_id),
        TermCounts {
            pending: TERMS,
            attested: 0,
            disputed: 0,
            released: 0,
            refunded: 0,
        }
    );
}

#[test]
fn term_counts_tracks_every_status_through_lifecycle() {
    let f = setup();
    let grant_id = f.create();

    // Term 0: Pending -> Attested -> Released
    f.escrow.attest_term(&grant_id, &0, &None);
    assert_eq!(
        f.escrow.term_counts(&grant_id),
        TermCounts {
            pending: TERMS - 1,
            attested: 1,
            disputed: 0,
            released: 0,
            refunded: 0,
        }
    );
    f.advance(WINDOW + 1);
    f.escrow.release_term(&grant_id, &0);
    assert_eq!(
        f.escrow.term_counts(&grant_id),
        TermCounts {
            pending: TERMS - 1,
            attested: 0,
            disputed: 0,
            released: 1,
            refunded: 0,
        }
    );

    // Term 1: Attested -> Disputed -> Refunded
    f.escrow.attest_term(&grant_id, &1, &None);
    f.escrow.dispute_term(&grant_id, &1);
    assert_eq!(
        f.escrow.term_counts(&grant_id),
        TermCounts {
            pending: TERMS - 2,
            attested: 0,
            disputed: 1,
            released: 1,
            refunded: 0,
        }
    );
    f.escrow.resolve_dispute(&grant_id, &1, &false);
    assert_eq!(
        f.escrow.term_counts(&grant_id),
        TermCounts {
            pending: TERMS - 2,
            attested: 0,
            disputed: 0,
            released: 1,
            refunded: 1,
        }
    );

    // Term 2: Attested -> Disputed -> Released
    f.escrow.attest_term(&grant_id, &2, &None);
    assert_eq!(
        f.escrow.term_counts(&grant_id),
        TermCounts {
            pending: TERMS - 3,
            attested: 1,
            disputed: 0,
            released: 1,
            refunded: 1,
        }
    );
    f.escrow.dispute_term(&grant_id, &2);
    assert_eq!(
        f.escrow.term_counts(&grant_id),
        TermCounts {
            pending: TERMS - 3,
            attested: 0,
            disputed: 1,
            released: 1,
            refunded: 1,
        }
    );
    f.escrow.resolve_dispute(&grant_id, &2, &true);
    assert_eq!(
        f.escrow.term_counts(&grant_id),
        TermCounts {
            pending: TERMS - 3,
            attested: 0,
            disputed: 0,
            released: 2,
            refunded: 1,
        }
    );

    // Final term 3: Attested -> Released (grant completes)
    f.attest_and_wait(grant_id, 3);
    f.escrow.release_term(&grant_id, &3);
    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Completed);
    assert_eq!(
        f.escrow.term_counts(&grant_id),
        TermCounts {
            pending: 0,
            attested: 0,
            disputed: 0,
            released: 3,
            refunded: 1,
        }
    );
}

#[test]
fn term_counts_on_cancelled_grant_matches_get_terms() {
    let f = setup();
    let grant_id = f.create();

    // Release term 0, refund term 1 via dispute, then cancel the rest.
    f.attest_and_wait(grant_id, 0);
    f.escrow.release_term(&grant_id, &0);
    f.escrow.attest_term(&grant_id, &1, &None);
    f.escrow.dispute_term(&grant_id, &1);
    f.escrow.resolve_dispute(&grant_id, &1, &false);
    f.escrow.cancel_grant(&grant_id);

    assert_eq!(
        f.escrow.term_counts(&grant_id),
        TermCounts {
            pending: TERMS - 2,
            attested: 0,
            disputed: 0,
            released: 1,
            refunded: 1,
        }
    );
}

#[test]
fn term_counts_handles_single_term_grant() {
    let f = setup();
    let grant_id = f.escrow.create_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &f.token.address,
        &TERM_AMOUNT,
        &1u32,
        &None,
    );

    assert_eq!(
        f.escrow.term_counts(&grant_id),
        TermCounts {
            pending: 1,
            ..Default::default()
        }
    );
    f.escrow.attest_term(&grant_id, &0, &None);
    assert_eq!(
        f.escrow.term_counts(&grant_id),
        TermCounts {
            attested: 1,
            ..Default::default()
        }
    );
    f.advance(WINDOW + 1);
    f.escrow.release_term(&grant_id, &0);
    assert_eq!(
        f.escrow.term_counts(&grant_id),
        TermCounts {
            released: 1,
            ..Default::default()
        }
    );
}

#[test]
fn term_counts_reports_unknown_grant() {
    let f = setup();
    let err = f.escrow.try_term_counts(&999).err().unwrap().unwrap();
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
            &None,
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
    let admin = Address::generate(&env);
    let registry = Address::generate(&env);
    let escrow_id = env.register(TuitionEscrow, ());
    let escrow = TuitionEscrowClient::new(&env, &escrow_id);

    escrow.initialize(&admin, &registry, &WINDOW);

    let expected = crate::events::EscrowInitialized {
        admin: admin.clone(),
        registry: registry.clone(),
        dispute_window: WINDOW,
        initialized_at: env.ledger().timestamp(),
    };
    assert!(has_event(&env, &escrow_id, &expected));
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
    f.registry
        .submit_documentation(&other_school, &String::from_str(&f.env, "sha256:kyb-pack"));
    f.registry.begin_verification(&other_school);
    f.registry.verify(&other_school);
    let healthy = f.escrow.create_grant(
        &f.sponsor,
        &f.beneficiary,
        &other_school,
        &f.token.address,
        &TERM_AMOUNT,
        &TERMS,
        &None,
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

        // Term state is packed into two entries per grant, a status bitmap and
        // a metadata vector, so those are the entries a long-lived grant needs
        // kept alive; the per-term `DataKey::Term` entries this once read are
        // not written any more.
        let (grant_ttl, state_ttl, record_ttl) = f.env.as_contract(&f.escrow.address, || {
            (
                f.env
                    .storage()
                    .persistent()
                    .get_ttl(&DataKey::Grant(grant_id)),
                f.env
                    .storage()
                    .persistent()
                    .get_ttl(&DataKey::TermStates(grant_id)),
                f.env
                    .storage()
                    .persistent()
                    .get_ttl(&DataKey::TermRecords(grant_id)),
            )
        });
        assert_eq!(grant_ttl, ENTRY_TTL_EXTEND);
        assert_eq!(state_ttl, ENTRY_TTL_EXTEND);
        assert_eq!(record_ttl, ENTRY_TTL_EXTEND);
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

// ----- sweep resource budget -------------------------------------------------

// Network invocation limits implemented by Stellar Mainnet, as snapshotted in
// soroban-sdk 27.0.6 `InvocationResourceLimits::mainnet()`
// (src/testutils/cost_estimate.rs), which cites
// https://lab.stellar.org/network-limits and `stellar network settings --network mainnet`.
const MAX_TX_INSTRUCTIONS: i64 = 400_000_000;
const MAX_TX_MEMORY_BYTES: i64 = 40 * 1024 * 1024; // 41_943_040
const MAX_TX_DISK_READ_ENTRIES: u32 = 200;
const MAX_TX_WRITE_ENTRIES: u32 = 200;
const MAX_TX_LEDGER_ENTRIES: u32 = 400;

#[test]
fn sweep_at_batch_cap_fits_within_network_limits() {
    let f = setup();
    // The default test harness enforces Mainnet limits on every invocation,
    // including its auth-snapshot hook. Disable that so this test can measure
    // the batch and assert against the explicit limit constants below.
    f.env.cost_estimate().disable_resource_limits();
    // A full batch is more grants than the default rate limit allows one
    // sponsor per window; the batch size is what this measures.
    f.escrow.set_grant_rate_limit(&(MAX_SWEEP + 1), &17_280);
    let mut ids = soroban_sdk::Vec::new(&f.env);
    for _ in 0..MAX_SWEEP {
        let grant_id = f.create();
        f.escrow.attest_term(&grant_id, &0, &None);
        ids.push_back(grant_id);
    }
    f.advance(WINDOW + 1);

    f.env.cost_estimate().budget().reset_unlimited();
    let released = f.escrow.sweep(&ids);
    assert_eq!(released, MAX_SWEEP, "every grant in the batch settles");

    let resources = f.env.cost_estimate().resources();
    println!("sweep at MAX_SWEEP={} -> instructions={}, mem_bytes={}, disk_read_entries={}, write_entries={}, memory_read_entries={}",
        MAX_SWEEP,
        resources.instructions,
        resources.mem_bytes,
        resources.disk_read_entries,
        resources.write_entries,
        resources.memory_read_entries,
    );

    assert!(
        resources.instructions > 0 && resources.mem_bytes > 0,
        "cost estimate must have metered the invocation"
    );
    assert!(
        resources.instructions <= MAX_TX_INSTRUCTIONS,
        "sweep full batch CPU {} exceeds limit {}",
        resources.instructions,
        MAX_TX_INSTRUCTIONS
    );
    assert!(
        resources.mem_bytes <= MAX_TX_MEMORY_BYTES,
        "sweep full batch memory {} exceeds limit {}",
        resources.mem_bytes,
        MAX_TX_MEMORY_BYTES
    );
    assert!(
        resources.disk_read_entries <= MAX_TX_DISK_READ_ENTRIES,
        "sweep full batch disk reads {} exceeds limit {}",
        resources.disk_read_entries,
        MAX_TX_DISK_READ_ENTRIES
    );
    assert!(
        resources.write_entries <= MAX_TX_WRITE_ENTRIES,
        "sweep full batch writes {} exceeds limit {}",
        resources.write_entries,
        MAX_TX_WRITE_ENTRIES
    );
    assert!(
        resources.memory_read_entries <= MAX_TX_LEDGER_ENTRIES,
        "sweep full batch ledger entries {} exceeds limit {}",
        resources.memory_read_entries,
        MAX_TX_LEDGER_ENTRIES
    );
}

// ----- delegated attestation -------------------------------------------------

#[test]
fn institution_can_delegate_attestation_to_a_third_party() {
    let f = setup();
    let grant_id = f.create();
    let delegate = Address::generate(&f.env);

    f.escrow.set_attester(&f.institution, &delegate);
    assert_eq!(f.escrow.get_attester(&f.institution), Some(delegate));

    f.escrow.attest_term(&grant_id, &0, &None);
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Attested
    );
}

#[test]
fn institution_can_revoke_the_delegate() {
    let f = setup();
    let grant_id = f.create();
    let delegate = Address::generate(&f.env);

    f.escrow.set_attester(&f.institution, &delegate);
    f.escrow.revoke_attester(&f.institution);
    assert_eq!(f.escrow.get_attester(&f.institution), None);

    // Once revoked, the institution attests directly again.
    f.escrow.attest_term(&grant_id, &0, &None);
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Attested
    );
}

#[test]
fn revoking_without_a_delegate_is_reported() {
    let f = setup();
    let err = f
        .escrow
        .try_revoke_attester(&f.institution)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::NoAttester);
}

#[test]
fn batch_configuration_defaults_and_updates() {
    let f = setup();
    assert_eq!(f.escrow.get_max_batch_size(), MAX_SWEEP);
    assert_eq!(f.escrow.get_config().max_batch_size, MAX_SWEEP);

    f.escrow.set_max_batch_size(&2);
    assert_eq!(f.escrow.get_max_batch_size(), 2);
    assert_eq!(f.escrow.get_config().max_batch_size, 2);
}

#[test]
fn batch_configuration_accepts_ceiling_and_rejects_out_of_range() {
    let f = setup();

    let err = f.escrow.try_set_max_batch_size(&0).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::InvalidBatchSize);

    let err = f
        .escrow
        .try_set_max_batch_size(&(MAX_BATCH_SIZE_CEILING + 1))
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::InvalidBatchSize);

    f.escrow.set_max_batch_size(&MAX_BATCH_SIZE_CEILING);
    assert_eq!(f.escrow.get_max_batch_size(), MAX_BATCH_SIZE_CEILING);

    f.escrow.set_max_batch_size(&1);
    assert_eq!(f.escrow.get_max_batch_size(), 1);
}

#[test]
#[should_panic]
fn set_attester_requires_the_institution_signature() {
    let f = setup();
    let delegate = Address::generate(&f.env);
    f.env.set_auths(&[]);
    f.escrow.set_attester(&f.institution, &delegate);
}

#[test]
#[should_panic]
fn delegated_attestation_requires_the_delegate_signature() {
    let f = setup();
    let grant_id = f.create();
    let delegate = Address::generate(&f.env);
    f.escrow.set_attester(&f.institution, &delegate);
    f.env.set_auths(&[]);
    f.escrow.attest_term(&grant_id, &0, &None);
}

// ----- checks-effects-interactions ------------------------------------------

/// A token that tries to re-enter `release_term` during `transfer`.
#[contract]
pub struct ReentrantToken;

#[contractimpl]
impl ReentrantToken {
    pub fn arm(env: Env, escrow: Address, grant_id: u64) {
        env.storage().instance().set(&symbol_short!("armed"), &true);
        env.storage()
            .instance()
            .set(&symbol_short!("escrow"), &escrow);
        env.storage()
            .instance()
            .set(&symbol_short!("grant"), &grant_id);
        env.storage().instance().set(&symbol_short!("xfer"), &0u32);
        env.storage()
            .instance()
            .set(&symbol_short!("reentered"), &false);
    }

    /// The escrow proves an address is a token contract before it moves funds,
    /// and asserts balance conservation after, so the mock has to answer both
    /// of those as a real token would.
    pub fn decimals(_env: Env) -> u32 {
        7
    }

    pub fn balance(env: Env, id: Address) -> i128 {
        env.storage().instance().get(&id).unwrap_or(0)
    }

    pub fn transfer(env: Env, _from: Address, _to: Address, _amount: i128) {
        // Double-entry bookkeeping, so `balance` tracks what the escrow holds.
        // Nothing mints here, so `_from` is simply allowed to go negative.
        let from_balance: i128 = env.storage().instance().get(&_from).unwrap_or(0);
        env.storage()
            .instance()
            .set(&_from, &(from_balance - _amount));
        let to_balance: i128 = env.storage().instance().get(&_to).unwrap_or(0);
        env.storage().instance().set(&_to, &(to_balance + _amount));

        let count: u32 = env
            .storage()
            .instance()
            .get(&symbol_short!("xfer"))
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&symbol_short!("xfer"), &(count + 1));

        let armed: bool = env
            .storage()
            .instance()
            .get(&symbol_short!("armed"))
            .unwrap_or(false);
        if armed {
            env.storage()
                .instance()
                .set(&symbol_short!("armed"), &false);
            let escrow: Address = env
                .storage()
                .instance()
                .get(&symbol_short!("escrow"))
                .unwrap();
            let grant_id: u64 = env
                .storage()
                .instance()
                .get(&symbol_short!("grant"))
                .unwrap();
            let client = TuitionEscrowClient::new(&env, &escrow);
            let succeeded = matches!(client.try_release_term(&grant_id, &0), Ok(Ok(())));
            env.storage()
                .instance()
                .set(&symbol_short!("reentered"), &succeeded);
        }
    }

    pub fn transfers(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&symbol_short!("xfer"))
            .unwrap_or(0)
    }

    pub fn reentered(env: Env) -> bool {
        env.storage()
            .instance()
            .get(&symbol_short!("reentered"))
            .unwrap_or(false)
    }
}

/// The state change lands before the token transfer: a reentrant `release_term`
/// sees the term as already released and cannot pay it a second time.
#[test]
fn release_commits_state_before_calling_the_token() {
    let f = setup();
    let token_id = f.env.register(ReentrantToken, ());
    let token = ReentrantTokenClient::new(&f.env, &token_id);
    f.escrow.allow_token(&token_id);
    let grant_id = f.escrow.create_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &token_id,
        &TERM_AMOUNT,
        &TERMS,
        &None,
    );
    token.arm(&f.escrow.address, &grant_id);

    f.escrow.attest_term(&grant_id, &0, &None);
    f.advance(WINDOW + 1);
    f.escrow.release_term(&grant_id, &0);

    assert_eq!(token.transfers(), 1, "release must pay exactly once");
    assert!(!token.reentered(), "reentrant release must be rejected");
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Released
    );
}

#[test]
#[should_panic]
fn set_max_batch_size_requires_admin_signature() {
    let f = setup();
    f.env.set_auths(&[]);
    f.escrow.set_max_batch_size(&5);
}

#[test]
fn sweep_respects_the_configured_batch_limit() {
    let f = setup();
    f.escrow.set_max_batch_size(&2);

    let first = f.create();
    let second = f.create();
    let third = f.create();
    f.escrow.attest_term(&first, &0, &None);
    f.escrow.attest_term(&second, &0, &None);
    f.advance(WINDOW + 1);

    let allowed = vec![&f.env, first, second];
    assert_eq!(f.escrow.sweep(&allowed), 2);

    let too_many = vec![&f.env, first, second, third];
    let err = f.escrow.try_sweep(&too_many).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::BatchTooLarge);
}

#[test]
fn settleable_respects_the_configured_batch_limit() {
    let f = setup();
    f.escrow.set_max_batch_size(&2);

    let first = f.create();
    let second = f.create();
    let third = f.create();
    f.escrow.attest_term(&first, &0, &None);
    f.escrow.attest_term(&second, &0, &None);
    f.advance(WINDOW + 1);

    let allowed = vec![&f.env, first, second];
    assert_eq!(f.escrow.settleable(&allowed), allowed);

    let too_many = vec![&f.env, first, second, third];
    let err = f.escrow.try_settleable(&too_many).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::BatchTooLarge);
}

// ----- admin rotation -------------------------------------------------------

#[test]
fn admin_rotation_hands_the_role_over_in_two_steps() {
    let f = setup();
    let new_admin = Address::generate(&f.env);

    f.escrow.propose_admin(&new_admin);
    // Proposing alone changes nothing.
    assert_eq!(f.escrow.get_config().admin, f.escrow_admin);
    assert_eq!(f.escrow.pending_admin(), Some(new_admin.clone()));

    f.escrow.accept_admin();
    assert_eq!(f.escrow.get_config().admin, new_admin);
    assert_eq!(f.escrow.pending_admin(), None);
}

#[test]
fn accept_admin_needs_the_pending_admins_signature() {
    let f = setup();
    let new_admin = Address::generate(&f.env);
    f.escrow.propose_admin(&new_admin);

    f.escrow.accept_admin();

    // The only authorisation accept_admin asked for is the pending admin's,
    // so neither the old admin nor any other address can accept for it.
    let auths = f.env.auths();
    assert_eq!(auths.len(), 1);
    assert_eq!(auths[0].0, new_admin);
}

#[test]
#[should_panic]
fn accept_admin_fails_without_the_pending_admins_signature() {
    let f = setup();
    f.escrow.propose_admin(&Address::generate(&f.env));
    f.env.set_auths(&[]);
    f.escrow.accept_admin();
}

#[test]
#[should_panic]
fn propose_admin_requires_the_current_admins_signature() {
    let f = setup();
    f.env.set_auths(&[]);
    f.escrow.propose_admin(&Address::generate(&f.env));
}

#[test]
fn accept_admin_without_a_proposal_is_rejected() {
    let f = setup();
    let err = f.escrow.try_accept_admin().err().unwrap().unwrap();
    assert_eq!(err, EscrowError::NoPendingAdmin);
}

#[test]
fn proposing_again_overwrites_the_pending_admin() {
    let f = setup();
    let first = Address::generate(&f.env);
    let second = Address::generate(&f.env);
    f.escrow.propose_admin(&first);
    f.escrow.propose_admin(&second);

    assert_eq!(f.escrow.pending_admin(), Some(second.clone()));
    f.escrow.accept_admin();
    assert_eq!(f.escrow.get_config().admin, second);
}

#[test]
fn the_admin_can_cancel_a_pending_proposal() {
    let f = setup();
    f.escrow.propose_admin(&Address::generate(&f.env));
    f.escrow.cancel_admin_proposal();

    assert_eq!(f.escrow.pending_admin(), None);
    assert_eq!(f.escrow.get_config().admin, f.escrow_admin);
    let err = f.escrow.try_accept_admin().err().unwrap().unwrap();
    assert_eq!(err, EscrowError::NoPendingAdmin);
    let err = f.escrow.try_cancel_admin_proposal().err().unwrap().unwrap();
    assert_eq!(err, EscrowError::NoPendingAdmin);
}

#[test]
fn rotation_publishes_proposed_and_changed_events() {
    let f = setup();
    let new_admin = Address::generate(&f.env);

    f.escrow.propose_admin(&new_admin);
    assert_eq!(f.env.events().all().events().len(), 1);

    f.escrow.accept_admin();
    assert_eq!(f.env.events().all().events().len(), 1);
}

#[test]
fn disputes_are_resolved_by_the_admin_in_office() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    f.escrow.dispute_term(&grant_id, &0);

    // Before rotation the old admin resolves.
    f.escrow.resolve_dispute(&grant_id, &0, &true);
    // `auths` reports the latest invocation, so read it before any other call.
    let resolver = f.env.auths()[0].0.clone();
    assert_eq!(resolver, f.escrow_admin);
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Released
    );

    // After rotation the new admin resolves, not the old one.
    let new_admin = Address::generate(&f.env);
    f.escrow.propose_admin(&new_admin);
    f.escrow.accept_admin();
    f.escrow.attest_term(&grant_id, &1, &None);
    f.escrow.dispute_term(&grant_id, &1);
    f.escrow.resolve_dispute(&grant_id, &1, &false);
    assert_eq!(f.env.auths()[0].0, new_admin);
    assert_eq!(
        f.escrow.get_term(&grant_id, &1).status,
        TermStatus::Refunded
    );
}

// ----- boundary values ------------------------------------------------------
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
        f.escrow.grants_by_sponsor(&f.sponsor, &0, &10),
        vec![&f.env, first, second]
    );
    assert_eq!(
        f.escrow.grants_by_institution(&f.institution),
        vec![&f.env, first, second]
    );

    // Settle a term on the first grant only.
    f.escrow.attest_term(&first, &0, &None);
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
    f.registry
        .submit_documentation(&other_school, &String::from_str(&f.env, "sha256:kyb-pack"));
    f.registry.begin_verification(&other_school);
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
        &None,
    );
    let c = f.escrow.create_grant(
        &other_sponsor,
        &f.beneficiary,
        &f.institution,
        &extra_token,
        &TERM_AMOUNT,
        &TERMS,
        &None,
    );
    let d = f.escrow.create_grant(
        &other_sponsor,
        &f.beneficiary,
        &other_school,
        &extra_token,
        &TERM_AMOUNT,
        &TERMS,
        &None,
    );

    assert_eq!(
        f.escrow.grants_by_sponsor(&f.sponsor, &0, &10),
        vec![&f.env, a, b]
    );
    assert_eq!(
        f.escrow.grants_by_sponsor(&other_sponsor, &0, &10),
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
    assert_eq!(f.escrow.grants_by_sponsor(&stranger, &0, &10).len(), 0);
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
    f.escrow.attest_term(&disputed, &0, &None);
    f.escrow.dispute_term(&disputed, &0);

    // Grant with a fresh, unattested term.
    let fresh = f.create();

    // Grant with an attested term still in its dispute window.
    let attested = f.create();
    f.escrow.attest_term(&attested, &0, &None);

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
            .try_attest_term(&grant, &term, &None)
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
        [
            crate::events::GrantCancelled {
                grant_id: fresh,
                sponsor: f.sponsor.clone(),
                terms_refunded: TERMS,
                amount_refunded: TERM_AMOUNT * i128::from(TERMS),
            }
            .to_xdr(&f.env, &f.escrow.address),
            // Cancellation also publishes the summary an indexer reads to see
            // a grant finish, as `cancelling_a_grant_emits_the_lifecycle_
            // summary_event` pins.
            crate::events::GrantLifecycleComplete {
                grant_id: fresh,
                status: GrantStatus::Cancelled,
                total_released: 0,
                total_refunded: TERM_AMOUNT * i128::from(TERMS),
                total_disputed: 0,
            }
            .to_xdr(&f.env, &f.escrow.address),
        ]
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

    let err = f
        .escrow
        .try_attest_term(&999, &0, &None)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::GrantNotFound);

    let grant = f.create();
    let err = f
        .escrow
        .try_attest_term(&grant, &TERMS, &None)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotFound);

    let err = f
        .escrow
        .try_attest_term(&grant, &1, &None)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::OutOfOrderTerm);

    f.escrow.attest_term(&grant, &0, &None);
    let err = f
        .escrow
        .try_attest_term(&grant, &0, &None)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotPending);

    // Attesting a term that is currently disputed.
    f.escrow.dispute_term(&grant, &0);
    let err = f
        .escrow
        .try_attest_term(&grant, &0, &None)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TermNotPending);

    // Attesting a term that has already been refunded.
    f.escrow.resolve_dispute(&grant, &0, &false);
    let err = f
        .escrow
        .try_attest_term(&grant, &0, &None)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::OutOfOrderTerm);

    // Attesting an already-released term on a still-active grant.
    let released = f.create();
    f.attest_and_wait(released, 0);
    f.escrow.release_term(&released, &0);
    let err = f
        .escrow
        .try_attest_term(&released, &0, &None)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::OutOfOrderTerm);

    // Attesting any term on a cancelled or completed grant.
    let cancelled = f.create();
    f.escrow.cancel_grant(&cancelled);
    let err = f
        .escrow
        .try_attest_term(&cancelled, &0, &None)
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
        .try_attest_term(&completed, &0, &None)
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
    f.escrow.attest_term(&grant, &0, &None);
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
    f.escrow.attest_term(&grant, &0, &None);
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
    f.escrow.attest_term(&open, &0, &None);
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

    f.escrow.attest_term(&grant, &0, &None);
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
    f.escrow.attest_term(&attested, &0, &None);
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
                &None,
            )
            .err()
            .unwrap()
            .unwrap(),
        EscrowError::NotInitialized
    );
    assert_eq!(
        uninit
            .try_attest_term(&0, &0, &None)
            .err()
            .unwrap()
            .unwrap(),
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
            &None,
        )
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::TokenNotAllowed);
    // No funds moved.
    assert_eq!(f.token.balance(&f.sponsor), SPONSOR_FUNDING);
    assert_eq!(f.escrow.next_grant_id(), 0);
    assert_eq!(f.escrow.grants_by_sponsor(&f.sponsor, &0, &10).len(), 0);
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
            &None,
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

/// `allow_token` is admin-only: with no signatures mocked the host rejects the
/// call before it can widen the allowlist.
#[test]
#[should_panic]
fn allow_token_requires_the_admin_signature() {
    let f = setup();
    let new_token = Address::generate(&f.env);

    f.env.set_auths(&[]);
    f.escrow.allow_token(&new_token);
}

/// `remove_token` is admin-only too, so a caller who is not the admin cannot
/// narrow the allowlist and block the sponsors who rely on a token.
#[test]
#[should_panic]
fn remove_token_requires_the_admin_signature() {
    let f = setup();
    assert!(f.escrow.is_token_allowed(&f.token.address));

    f.env.set_auths(&[]);
    f.escrow.remove_token(&f.token.address);
}

// ----- packed term states and reentrancy ------------------------------------

#[test]
fn term_states_are_packed_into_constant_number_of_storage_entries() {
    let f = setup();
    let terms = 25u32;
    let proof = String::from_str(&f.env, "ipfs://term-1-proof");
    let grant_id = f.escrow.create_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &f.token.address,
        &TERM_AMOUNT,
        &terms,
        &None,
    );

    let mut disputed_terms = 0usize;
    for term in 0..terms {
        let evidence = if term == 1 { Some(proof.clone()) } else { None };
        f.escrow.attest_term(&grant_id, &term, &evidence);
        if term % 3 == 0 {
            f.escrow.dispute_term(&grant_id, &term);
            f.escrow.resolve_dispute(&grant_id, &term, &(term % 2 == 0));
            disputed_terms += 1;
        } else {
            f.advance(WINDOW + 1);
            f.escrow.release_term(&grant_id, &term);
        }
    }

    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Completed);
    let stored_entries = count_persistent_entries_for(&f.env, &f.escrow.address);

    // The guarantee is that term state costs a constant number of ledger
    // entries however many terms a grant has: a three-bit status bitmap plus
    // one metadata vector, rather than an entry per term. Settling a one-term
    // grant the same way must therefore leave the same number of entries
    // behind. Asserting a fixed total instead would only pin how many indexes
    // the contract happened to keep on the day it was written.
    //
    // A dispute record is the one per-term entry that survives this, and
    // deliberately: it is keyed by term because each disputed term carries its
    // own tier and deadline, and it outlives resolution so a settled dispute
    // cannot be resolved twice. It is not term state, so it is subtracted
    // rather than counted against the packing guarantee.
    let single = setup();
    let single_id = single.escrow.create_grant(
        &single.sponsor,
        &single.beneficiary,
        &single.institution,
        &single.token.address,
        &TERM_AMOUNT,
        &1u32,
        &None,
    );
    single.escrow.attest_term(&single_id, &0, &None);
    single.advance(WINDOW + 1);
    single.escrow.release_term(&single_id, &0);
    let single_entries = count_persistent_entries_for(&single.env, &single.escrow.address);

    assert_eq!(
        stored_entries - disputed_terms,
        single_entries,
        "a {terms}-term grant must not cost more persistent entries than a one-term \
         grant, once its {disputed_terms} per-dispute records are set aside"
    );

    let timeline = f.escrow.get_terms(&grant_id);
    assert_eq!(timeline.len(), terms);
    for term in 0..terms {
        let expected = if term % 3 == 0 && term % 2 == 1 {
            TermStatus::Refunded
        } else {
            TermStatus::Released
        };
        assert_eq!(timeline.get(term).unwrap().status, expected);
    }
    assert_eq!(timeline.get(1).unwrap().evidence_hash, Some(proof.clone()));
    assert_eq!(f.escrow.get_term(&grant_id, &1).evidence_hash, Some(proof));
}

#[test]
fn reentrancy_guard_blocks_create_grant_and_clears_after_success() {
    let f = setup();
    let sponsor_before = f.token.balance(&f.sponsor);
    f.set_reentrancy_guard(true);

    let err = f
        .escrow
        .try_create_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &TERM_AMOUNT,
            &TERMS,
            &None,
        )
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::Reentrancy);
    assert_eq!(f.token.balance(&f.sponsor), sponsor_before);
    assert_eq!(f.escrow.next_grant_id(), 0);

    f.set_reentrancy_guard(false);
    f.create();
    assert!(!f.reentrancy_guard_set());
}

#[test]
fn reentrancy_guard_blocks_release_term_without_paying() {
    let f = setup();
    let grant_id = f.create();
    f.attest_and_wait(grant_id, 0);
    f.set_reentrancy_guard(true);

    let err = f
        .escrow
        .try_release_term(&grant_id, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::Reentrancy);
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Attested
    );
    assert_eq!(f.token.balance(&f.school_payout), 0);
}

#[test]
fn reentrancy_guard_blocks_sweep_without_paying() {
    let f = setup();
    let grant_id = f.create();
    f.attest_and_wait(grant_id, 0);
    f.set_reentrancy_guard(true);
    let ids = vec![&f.env, grant_id];

    let err = f.escrow.try_sweep(&ids).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::Reentrancy);
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Attested
    );
    assert_eq!(f.escrow.get_grant(&grant_id).next_term, 0);
    assert_eq!(f.token.balance(&f.school_payout), 0);
}

#[test]
fn reentrancy_guard_blocks_dispute_refund_without_paying() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    f.escrow.dispute_term(&grant_id, &0);
    let escrow_before = f.token.balance(&f.escrow.address);
    f.set_reentrancy_guard(true);

    let err = f
        .escrow
        .try_resolve_dispute(&grant_id, &0, &false)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::Reentrancy);
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Disputed
    );
    assert_eq!(f.token.balance(&f.escrow.address), escrow_before);
}

#[test]
fn reentrancy_guard_blocks_cancel_refund_without_paying() {
    let f = setup();
    let grant_id = f.create();
    let sponsor_before = f.token.balance(&f.sponsor);
    f.set_reentrancy_guard(true);

    let err = f.escrow.try_cancel_grant(&grant_id).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::Reentrancy);
    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Active);
    assert_eq!(f.token.balance(&f.sponsor), sponsor_before);
}

#[test]
fn successful_token_entrypoints_clear_the_reentrancy_guard() {
    let f = setup();
    let grant_id = f.create();
    assert!(!f.reentrancy_guard_set());

    f.attest_and_wait(grant_id, 0);
    f.escrow.release_term(&grant_id, &0);
    assert!(!f.reentrancy_guard_set());

    f.escrow.attest_term(&grant_id, &1, &None);
    f.escrow.dispute_term(&grant_id, &1);
    f.escrow.resolve_dispute(&grant_id, &1, &false);
    assert!(!f.reentrancy_guard_set());

    let swept = f.create();
    f.attest_and_wait(swept, 0);
    assert_eq!(f.escrow.sweep(&vec![&f.env, swept]), 1);
    assert!(!f.reentrancy_guard_set());

    let cancelled = f.create();
    f.escrow.cancel_grant(&cancelled);
    assert!(!f.reentrancy_guard_set());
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
        &None,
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

// ----- multi-token ---------------------------------------------------------

#[test]
fn multi_token_grant_pays_and_refunds_each_term_in_its_own_token() {
    let f = setup();
    let issuer = Address::generate(&f.env);
    let other_id = f.env.register_stellar_asset_contract_v2(issuer).address();
    token::StellarAssetClient::new(&f.env, &other_id).mint(&f.sponsor, &SPONSOR_FUNDING);
    let other = token::TokenClient::new(&f.env, &other_id);

    let grant_id = f.escrow.create_multi_token_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &vec![&f.env, f.token.address.clone(), other_id.clone()],
        &vec![&f.env, TERM_AMOUNT, 2 * TERM_AMOUNT],
    );
    f.attest_and_wait(grant_id, 0);
    f.escrow.release_term(&grant_id, &0);
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
    assert_eq!(other.balance(&f.school_payout), 0);

    let grant = f.escrow.get_grant(&grant_id);
    assert_eq!(grant.total_released, TERM_AMOUNT);
    assert!(f
        .escrow
        .beneficiary_grants(&f.beneficiary)
        .contains(grant_id));

    f.escrow.cancel_grant(&grant_id);
    assert_eq!(other.balance(&f.sponsor), SPONSOR_FUNDING);
    assert_eq!(other.balance(&f.escrow.address), 0);
}

#[test]
fn multi_token_grant_rejects_mismatched_lists() {
    let f = setup();
    assert!(f
        .escrow
        .try_create_multi_token_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &vec![&f.env, f.token.address.clone()],
            &vec![&f.env, TERM_AMOUNT, TERM_AMOUNT],
        )
        .is_err());
}

// ----- partial release -----------------------------------------------------

#[test]
fn partial_release_pays_part_then_the_remainder() {
    let f = setup();
    let grant_id = f.create();
    f.attest_and_wait(grant_id, 0);
    let part = TERM_AMOUNT / 5;

    f.escrow.release_partial(&grant_id, &0, &part);
    assert_eq!(f.token.balance(&f.school_payout), part);
    assert_eq!(
        f.escrow.locked_amount(&grant_id),
        TERM_AMOUNT * i128::from(TERMS) - part
    );

    f.escrow.release_term(&grant_id, &0);
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
    assert_eq!(f.escrow.get_grant(&grant_id).total_released, TERM_AMOUNT);
}

#[test]
fn partial_release_is_refused_early_or_for_the_whole_term() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    assert!(f.escrow.try_release_partial(&grant_id, &0, &1).is_err());

    f.advance(WINDOW + 1);
    assert!(f.escrow.try_release_partial(&grant_id, &0, &0).is_err());
    assert!(f
        .escrow
        .try_release_partial(&grant_id, &0, &TERM_AMOUNT)
        .is_err());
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

// ----- per-grant dispute window ---------------------------------------------

#[test]
fn create_grant_defaults_to_config_dispute_window() {
    let f = setup();
    let grant_id = f.create_with_window(None);

    let grant = f.escrow.get_grant(&grant_id);
    assert_eq!(grant.dispute_window, WINDOW);

    f.escrow.attest_term(&grant_id, &0, &None);
    let term = f.escrow.get_term(&grant_id, &0);
    assert_eq!(term.release_after, term.attested_at + WINDOW);
}

#[test]
fn create_grant_accepts_shorter_custom_dispute_window() {
    let f = setup();
    let custom_window: u64 = 2 * 24 * 60 * 60; // 2 days (< 7-day contract default)
    let grant_id = f.create_with_window(Some(custom_window));

    assert_eq!(f.escrow.get_grant(&grant_id).dispute_window, custom_window);

    f.escrow.attest_term(&grant_id, &0, &None);
    let term = f.escrow.get_term(&grant_id, &0);
    assert_eq!(term.release_after, term.attested_at + custom_window);

    // Still locked just before the custom window closes.
    f.advance(custom_window - 1);
    let err = f
        .escrow
        .try_release_term(&grant_id, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::DisputeWindowOpen);

    // Once the 2-day window closes, disputes are rejected and release succeeds
    // even though the contract-wide 7-day default has not elapsed.
    f.advance(1);
    let err = f
        .escrow
        .try_dispute_term(&grant_id, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::DisputeWindowClosed);

    f.escrow.release_term(&grant_id, &0);
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Released
    );
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
}

#[test]
fn create_grant_accepts_longer_custom_dispute_window() {
    let f = setup();
    let long_window: u64 = 30 * 24 * 60 * 60; // 30 days (> 7-day contract default)
    let grant_id = f.create_with_window(Some(long_window));

    assert_eq!(f.escrow.get_grant(&grant_id).dispute_window, long_window);
    f.escrow.attest_term(&grant_id, &0, &None);

    // Passing the 7-day contract default does NOT open release for a 30-day grant.
    f.advance(WINDOW + 1);
    let err = f
        .escrow
        .try_release_term(&grant_id, &0)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::DisputeWindowOpen);

    // The sponsor can still dispute after the contract default has passed.
    f.escrow.dispute_term(&grant_id, &0);
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Disputed
    );
}

#[test]
fn create_grant_accepts_boundary_dispute_windows() {
    let f = setup();
    let min_id = f.create_with_window(Some(MIN_DISPUTE_WINDOW));
    let max_id = f.create_with_window(Some(MAX_DISPUTE_WINDOW));

    assert_eq!(
        f.escrow.get_grant(&min_id).dispute_window,
        MIN_DISPUTE_WINDOW
    );
    assert_eq!(
        f.escrow.get_grant(&max_id).dispute_window,
        MAX_DISPUTE_WINDOW
    );
}

#[test]
fn create_grant_rejects_out_of_range_dispute_windows() {
    let f = setup();
    let initial_balance = f.token.balance(&f.sponsor);

    for bad_window in [
        0u64,
        MIN_DISPUTE_WINDOW - 1,
        MAX_DISPUTE_WINDOW + 1,
        u64::MAX,
    ] {
        let err = f
            .escrow
            .try_create_grant(
                &f.sponsor,
                &f.beneficiary,
                &f.institution,
                &f.token.address,
                &TERM_AMOUNT,
                &TERMS,
                &Some(bad_window),
            )
            .err()
            .unwrap()
            .unwrap();
        assert_eq!(err, EscrowError::InvalidDisputeWindow);
    }

    // Rejected calls must not pull any funds or allocate grant ids.
    assert_eq!(f.token.balance(&f.sponsor), initial_balance);
    assert_eq!(f.token.balance(&f.escrow.address), 0);
    assert_eq!(f.escrow.next_grant_id(), 0);
}

#[test]
fn grants_with_different_windows_settle_independently() {
    let f = setup();
    let short_window: u64 = 24 * 60 * 60; // 1 day
    let long_window: u64 = 30 * 24 * 60 * 60; // 30 days

    let short_grant = f.create_with_window(Some(short_window));
    let default_grant = f.create_with_window(None);
    let long_grant = f.create_with_window(Some(long_window));

    f.escrow.attest_term(&short_grant, &0, &None);
    f.escrow.attest_term(&default_grant, &0, &None);
    f.escrow.attest_term(&long_grant, &0, &None);

    let batch = vec![&f.env, short_grant, default_grant, long_grant];

    // After 1 day: only the short-window grant is settleable.
    f.advance(short_window);
    assert_eq!(f.escrow.settleable(&batch), vec![&f.env, short_grant]);
    assert_eq!(f.escrow.sweep(&batch), 1);
    assert_eq!(
        f.escrow.get_term(&short_grant, &0).status,
        TermStatus::Released
    );
    assert_eq!(
        f.escrow.get_term(&default_grant, &0).status,
        TermStatus::Attested
    );
    assert_eq!(
        f.escrow.get_term(&long_grant, &0).status,
        TermStatus::Attested
    );

    // After 7 days total: the default-window grant becomes settleable.
    f.advance(WINDOW - short_window);
    assert_eq!(f.escrow.settleable(&batch), vec![&f.env, default_grant]);
    assert_eq!(f.escrow.sweep(&batch), 1);
    assert_eq!(
        f.escrow.get_term(&default_grant, &0).status,
        TermStatus::Released
    );
    assert_eq!(
        f.escrow.get_term(&long_grant, &0).status,
        TermStatus::Attested
    );

    // After 30 days total: the long-window grant finally settles.
    f.advance(long_window - WINDOW);
    assert_eq!(f.escrow.settleable(&batch), vec![&f.env, long_grant]);
    assert_eq!(f.escrow.sweep(&batch), 1);
    assert_eq!(
        f.escrow.get_term(&long_grant, &0).status,
        TermStatus::Released
    );
}

#[test]
fn attest_term_rejects_timestamp_overflow() {
    let f = setup();
    let grant_id = f.create_with_window(Some(MIN_DISPUTE_WINDOW));
    f.env
        .ledger()
        .with_mut(|l| l.timestamp = u64::MAX - MIN_DISPUTE_WINDOW + 1);

    let err = f
        .escrow
        .try_attest_term(&grant_id, &0, &None)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::Overflow);
}

// ----- per-sponsor grant index ----------------------------------------------

#[test]
fn grants_by_sponsor_returns_creation_order() {
    let f = setup();
    let first = f.create();
    let second = f.create();
    let third = f.create();

    let page = f.escrow.grants_by_sponsor(&f.sponsor, &0, &10);
    assert_eq!(page.len(), 3);
    assert_eq!(page.get(0).unwrap(), first);
    assert_eq!(page.get(1).unwrap(), second);
    assert_eq!(page.get(2).unwrap(), third);
}

#[test]
fn grants_by_sponsor_pages_through_index() {
    let f = setup();
    let a = f.create();
    let b = f.create();
    let c = f.create();

    let first = f.escrow.grants_by_sponsor(&f.sponsor, &0, &2);
    assert_eq!(first.len(), 2);
    assert_eq!(first.get(0).unwrap(), a);
    assert_eq!(first.get(1).unwrap(), b);

    let second = f.escrow.grants_by_sponsor(&f.sponsor, &2, &2);
    assert_eq!(second.len(), 1, "last page is short");
    assert_eq!(second.get(0).unwrap(), c);
}

#[test]
fn grants_by_sponsor_isolates_different_sponsors() {
    let f = setup();
    let other_sponsor = Address::generate(&f.env);
    token::StellarAssetClient::new(&f.env, &f.token.address).mint(&other_sponsor, &SPONSOR_FUNDING);

    // Interleave grant creations across both sponsors so global grant ids
    // are non-contiguous within each sponsor's index.
    let a0 = f.create();
    let b0 = f.escrow.create_grant(
        &other_sponsor,
        &f.beneficiary,
        &f.institution,
        &f.token.address,
        &TERM_AMOUNT,
        &TERMS,
        &None,
    );
    let a1 = f.create();
    let b1 = f.escrow.create_grant(
        &other_sponsor,
        &f.beneficiary,
        &f.institution,
        &f.token.address,
        &TERM_AMOUNT,
        &TERMS,
        &None,
    );
    let a2 = f.create();

    assert_eq!(f.escrow.sponsor_grant_count(&f.sponsor), 3);
    assert_eq!(f.escrow.sponsor_grant_count(&other_sponsor), 2);

    let a_grants = f.escrow.grants_by_sponsor(&f.sponsor, &0, &10);
    assert_eq!(a_grants.len(), 3);
    assert_eq!(a_grants.get(0).unwrap(), a0);
    assert_eq!(a_grants.get(1).unwrap(), a1);
    assert_eq!(a_grants.get(2).unwrap(), a2);

    let b_grants = f.escrow.grants_by_sponsor(&other_sponsor, &0, &10);
    assert_eq!(b_grants.len(), 2);
    assert_eq!(b_grants.get(0).unwrap(), b0);
    assert_eq!(b_grants.get(1).unwrap(), b1);
}

#[test]
fn grants_by_sponsor_spans_multiple_institutions() {
    let f = setup();
    let second_school = Address::generate(&f.env);
    f.registry.register(
        &second_school,
        &Address::generate(&f.env),
        &String::from_str(&f.env, "Second College"),
        &String::from_str(&f.env, "KE"),
    );
    f.registry
        .submit_documentation(&second_school, &String::from_str(&f.env, "sha256:kyb-pack"));
    f.registry.begin_verification(&second_school);
    f.registry.verify(&second_school);

    let g0 = f.create();
    let g1 = f.escrow.create_grant(
        &f.sponsor,
        &f.beneficiary,
        &second_school,
        &f.token.address,
        &TERM_AMOUNT,
        &TERMS,
        &None,
    );

    assert_eq!(f.escrow.sponsor_grant_count(&f.sponsor), 2);
    let page = f.escrow.grants_by_sponsor(&f.sponsor, &0, &10);
    assert_eq!(page.len(), 2);
    assert_eq!(page.get(0).unwrap(), g0);
    assert_eq!(page.get(1).unwrap(), g1);
}

#[test]
fn grants_by_sponsor_past_the_end_is_empty_not_an_error() {
    let f = setup();
    f.create();
    assert_eq!(f.escrow.grants_by_sponsor(&f.sponsor, &1, &10).len(), 0);
    assert_eq!(f.escrow.grants_by_sponsor(&f.sponsor, &99, &10).len(), 0);
    assert_eq!(
        f.escrow.grants_by_sponsor(&f.sponsor, &u32::MAX, &10).len(),
        0
    );
}

#[test]
fn grants_by_sponsor_unknown_sponsor_is_empty() {
    let f = setup();
    f.create();
    let unknown = Address::generate(&f.env);

    assert_eq!(f.escrow.sponsor_grant_count(&unknown), 0);
    assert_eq!(f.escrow.grants_by_sponsor(&unknown, &0, &10).len(), 0);
}

#[test]
fn grants_by_sponsor_zero_limit_returns_empty() {
    let f = setup();
    f.create();
    assert_eq!(f.escrow.grants_by_sponsor(&f.sponsor, &0, &0).len(), 0);
}

#[test]
fn grants_by_sponsor_clamps_oversized_limit() {
    let f = setup();
    let total = MAX_PAGE + 2;
    // Paging is what is under test, not the creation rate limit, and the
    // default policy allows fewer grants per window than one page holds.
    f.escrow.set_grant_rate_limit(&(total + 1), &17_280);
    for _ in 0..total {
        f.escrow.create_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &1,
            &1,
            &None,
        );
    }

    // Asking for more than MAX_PAGE must not error; it caps the page at MAX_PAGE.
    let first = f
        .escrow
        .grants_by_sponsor(&f.sponsor, &0, &(MAX_PAGE + 5_000));
    assert_eq!(first.len(), MAX_PAGE);
    assert_eq!(first.get(0).unwrap(), 0);
    assert_eq!(first.get(MAX_PAGE - 1).unwrap(), u64::from(MAX_PAGE - 1));

    let rest = f.escrow.grants_by_sponsor(&f.sponsor, &MAX_PAGE, &10);
    assert_eq!(rest.len(), 2);
    assert_eq!(rest.get(0).unwrap(), u64::from(MAX_PAGE));
    assert_eq!(rest.get(1).unwrap(), u64::from(MAX_PAGE + 1));
}

#[test]
fn grants_by_sponsor_retains_completed_and_cancelled_grants() {
    let f = setup();
    let active = f.create();
    let completed = f.create();
    let cancelled = f.create();

    for term in 0..TERMS {
        f.attest_and_wait(completed, term);
        f.escrow.release_term(&completed, &term);
    }
    f.escrow.cancel_grant(&cancelled);

    assert_eq!(f.escrow.get_grant(&active).status, GrantStatus::Active);
    assert_eq!(
        f.escrow.get_grant(&completed).status,
        GrantStatus::Completed
    );
    assert_eq!(
        f.escrow.get_grant(&cancelled).status,
        GrantStatus::Cancelled
    );

    // The index records every grant the sponsor created regardless of status;
    // callers filter by status if they want only active grants.
    assert_eq!(f.escrow.sponsor_grant_count(&f.sponsor), 3);
    let page = f.escrow.grants_by_sponsor(&f.sponsor, &0, &10);
    assert_eq!(page.len(), 3);
    assert_eq!(page.get(0).unwrap(), active);
    assert_eq!(page.get(1).unwrap(), completed);
    assert_eq!(page.get(2).unwrap(), cancelled);
}

#[test]
fn grants_by_sponsor_ignores_failed_grant_creation() {
    let f = setup();
    let ghost_school = Address::generate(&f.env);

    assert!(f
        .escrow
        .try_create_grant(
            &f.sponsor,
            &f.beneficiary,
            &ghost_school,
            &f.token.address,
            &TERM_AMOUNT,
            &TERMS,
            &None,
        )
        .is_err());
    assert!(f
        .escrow
        .try_create_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &0,
            &TERMS,
            &None,
        )
        .is_err());
    assert!(f
        .escrow
        .try_create_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &TERM_AMOUNT,
            &0,
            &None,
        )
        .is_err());

    assert_eq!(f.escrow.sponsor_grant_count(&f.sponsor), 0);
    assert_eq!(f.escrow.grants_by_sponsor(&f.sponsor, &0, &10).len(), 0);
}

#[test]
fn grants_by_sponsor_agrees_with_sponsor_grant_count() {
    let f = setup();
    for _ in 0..5 {
        f.create();
    }
    assert_eq!(f.escrow.sponsor_grant_count(&f.sponsor), 5);
    assert_eq!(
        f.escrow.grants_by_sponsor(&f.sponsor, &0, &MAX_PAGE).len(),
        f.escrow.sponsor_grant_count(&f.sponsor)
    );
}

// ----- upgrades (#11) -------------------------------------------------------

fn hash(env: &Env, byte: u8) -> BytesN<32> {
    BytesN::from_array(env, &[byte; 32])
}

#[test]
fn upgrade_proposal_is_visible_and_cancellable() {
    let f = setup();
    assert_eq!(f.escrow.pending_upgrade(), None);

    let h = hash(&f.env, 7);
    f.escrow.propose_upgrade(&h);
    let pending = f.escrow.pending_upgrade().unwrap();
    assert_eq!(pending.wasm_hash, h);
    assert_eq!(
        pending.executable_after,
        f.env.ledger().timestamp() + UPGRADE_TIMELOCK_SECS
    );

    f.escrow.cancel_upgrade();
    assert_eq!(f.escrow.pending_upgrade(), None);
    assert_eq!(
        f.escrow.try_cancel_upgrade().err().unwrap().unwrap(),
        EscrowError::NoPendingUpgrade
    );
}

#[test]
fn upgrade_cannot_apply_before_timelock_or_without_proposal() {
    let f = setup();
    assert_eq!(
        f.escrow.try_apply_upgrade().err().unwrap().unwrap(),
        EscrowError::NoPendingUpgrade
    );

    f.escrow.propose_upgrade(&hash(&f.env, 7));
    f.advance(UPGRADE_TIMELOCK_SECS - 1);
    assert_eq!(
        f.escrow.try_apply_upgrade().err().unwrap().unwrap(),
        EscrowError::UpgradeTimelockActive
    );
    assert!(f.escrow.pending_upgrade().is_some());
}

#[test]
fn an_upgrade_attempt_cannot_change_escrowed_funds() {
    let f = setup();
    let grant_id = f.create();
    let total = TERM_AMOUNT * i128::from(TERMS);
    let escrow_balance = f.token.balance(&f.escrow.address);
    let sponsor_balance = f.token.balance(&f.sponsor);

    f.escrow.propose_upgrade(&hash(&f.env, 9));
    f.advance(UPGRADE_TIMELOCK_SECS);
    // The host rejects a hash that was never uploaded, which shows apply_upgrade
    // got as far as swapping code. A real swap needs a built WASM (see the PR).
    assert!(f.escrow.try_apply_upgrade().is_err());

    assert_eq!(f.escrow.locked_amount(&grant_id), total);
    assert_eq!(f.token.balance(&f.escrow.address), escrow_balance);
    assert_eq!(f.token.balance(&f.sponsor), sponsor_balance);
    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Active);
}

#[test]
fn a_sponsor_can_still_cancel_while_an_upgrade_is_pending() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.propose_upgrade(&hash(&f.env, 9));

    f.escrow.cancel_grant(&grant_id);
    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Cancelled);
    assert_eq!(f.token.balance(&f.sponsor), SPONSOR_FUNDING);
}

// ----- event emission -------------------------------------------------------

#[test]
fn create_grant_emits_grant_created() {
    let f = setup();
    let grant_id = f.create();
    let total = TERM_AMOUNT * i128::from(TERMS);
    let expected = crate::events::GrantCreated {
        grant_id,
        sponsor: f.sponsor.clone(),
        institution: f.institution.clone(),
        beneficiary: f.beneficiary.clone(),
        token: f.token.address.clone(),
        term_amount: TERM_AMOUNT,
        terms_total: TERMS,
        total_funded: total,
    };
    assert!(has_event(&f.env, &f.escrow.address, &expected));
}

#[test]
fn attest_term_emits_term_attested() {
    let f = setup();
    let grant_id = f.create();
    let now = f.env.ledger().timestamp();
    f.escrow.attest_term(&grant_id, &0, &None);
    let expected = crate::events::TermAttested {
        grant_id,
        term_index: 0,
        institution: f.institution.clone(),
        attested_at: now,
        evidence_hash: None,
        release_after: now + WINDOW,
    };
    assert!(has_event(&f.env, &f.escrow.address, &expected));
}

#[test]
fn release_term_emits_term_released() {
    let f = setup();
    let grant_id = f.create();
    f.attest_and_wait(grant_id, 0);
    f.escrow.release_term(&grant_id, &0);
    let expected = crate::events::TermReleased {
        grant_id,
        term_index: 0,
        payout: f.school_payout.clone(),
        amount: TERM_AMOUNT,
    };
    assert!(has_event(&f.env, &f.escrow.address, &expected));
}

#[test]
fn dispute_term_emits_term_disputed() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    let disputed_at = f.env.ledger().timestamp();
    f.escrow.dispute_term(&grant_id, &0);
    let expected = crate::events::TermDisputed {
        grant_id,
        term_index: 0,
        sponsor: f.sponsor.clone(),
        disputed_at,
    };
    assert!(has_event(&f.env, &f.escrow.address, &expected));
}

#[test]
fn resolve_dispute_release_emits_dispute_resolved() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    f.escrow.dispute_term(&grant_id, &0);
    f.escrow.resolve_dispute(&grant_id, &0, &true);
    let expected = crate::events::DisputeResolved {
        grant_id,
        term_index: 0,
        released: true,
        amount: TERM_AMOUNT,
    };
    assert!(has_event(&f.env, &f.escrow.address, &expected));
}

#[test]
fn resolve_dispute_refund_emits_refund_and_dispute_resolved() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    f.escrow.dispute_term(&grant_id, &0);
    f.escrow.resolve_dispute(&grant_id, &0, &false);

    let refunded = crate::events::TermRefunded {
        grant_id,
        term_index: 0,
        sponsor: f.sponsor.clone(),
        amount: TERM_AMOUNT,
    };
    let resolved = crate::events::DisputeResolved {
        grant_id,
        term_index: 0,
        released: false,
        amount: TERM_AMOUNT,
    };
    let all = f.env.events().all();
    let expected_refund = refunded.to_xdr(&f.env, &f.escrow.address);
    let expected_resolved = resolved.to_xdr(&f.env, &f.escrow.address);
    let events = all.events();
    assert!(events.iter().any(|e| e == &expected_refund));
    assert!(events.iter().any(|e| e == &expected_resolved));
}

#[test]
fn cancel_grant_emits_grant_cancelled() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.cancel_grant(&grant_id);
    let expected = crate::events::GrantCancelled {
        grant_id,
        sponsor: f.sponsor.clone(),
        terms_refunded: TERMS,
        amount_refunded: TERM_AMOUNT * i128::from(TERMS),
    };
    assert!(has_event(&f.env, &f.escrow.address, &expected));
}

#[test]
fn grant_completion_emits_grant_completed() {
    let f = setup();
    let grant_id = f.create();
    for term in 0..TERMS {
        f.attest_and_wait(grant_id, term);
        f.escrow.release_term(&grant_id, &term);
    }
    let expected = crate::events::GrantCompleted {
        grant_id,
        terms_total: TERMS,
    };
    assert!(has_event(&f.env, &f.escrow.address, &expected));
}

#[test]
fn sweep_emits_term_released_for_each_settled_term() {
    let f = setup();
    let a = f.create();
    let b = f.create();
    f.escrow.attest_term(&a, &0, &None);
    f.escrow.attest_term(&b, &0, &None);
    f.advance(WINDOW + 1);
    f.escrow.sweep(&vec![&f.env, a, b]);

    let ev_a = crate::events::TermReleased {
        grant_id: a,
        term_index: 0,
        payout: f.school_payout.clone(),
        amount: TERM_AMOUNT,
    };
    let ev_b = crate::events::TermReleased {
        grant_id: b,
        term_index: 0,
        payout: f.school_payout.clone(),
        amount: TERM_AMOUNT,
    };
    let all = f.env.events().all();
    let events = all.events();
    assert!(events
        .iter()
        .any(|e| e == &ev_a.to_xdr(&f.env, &f.escrow.address)));
    assert!(events
        .iter()
        .any(|e| e == &ev_b.to_xdr(&f.env, &f.escrow.address)));
}

// ----- overflow guards ------------------------------------------------------

#[test]
fn create_grant_rejects_overflow_at_i128_max_boundary() {
    let f = setup();
    let err = f
        .escrow
        .try_create_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &i128::MAX,
            &2u32,
            &None,
        )
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::Overflow);
}

#[test]
fn create_grant_rejects_overflow_just_past_safe_boundary() {
    let f = setup();
    let term_amount = i128::MAX / 2 + 1;
    let err = f
        .escrow
        .try_create_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &term_amount,
            &2u32,
            &None,
        )
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::Overflow);
}

#[test]
fn create_grant_accepts_max_safe_boundary() {
    let f = setup();
    let term_amount = i128::MAX / 2;
    let total = term_amount * 2;
    let token_admin = Address::generate(&f.env);
    let sac = f
        .env
        .register_stellar_asset_contract_v2(token_admin.clone());
    let token_id = sac.address();
    token::StellarAssetClient::new(&f.env, &token_id).mint(&f.sponsor, &total);
    f.escrow.allow_token(&token_id);
    let grant_id = f.escrow.create_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &token_id,
        &term_amount,
        &2u32,
        &None,
    );
    assert_eq!(f.escrow.locked_amount(&grant_id), total);
}

#[test]
fn locked_amount_reports_overflow_for_malformed_stored_grant() {
    let f = setup();
    let grant_id = f.create();
    let bad = Grant {
        sponsor: f.sponsor.clone(),
        beneficiary: f.beneficiary.clone(),
        institution: f.institution.clone(),
        token: f.token.address.clone(),
        term_amount: i128::MAX,
        terms_total: 2,
        next_term: 0,
        status: GrantStatus::Active,
        created_at: 0,
        total_released: 0,
        total_refunded: 0,
        total_disputed: 0,
        dispute_window: WINDOW,
        depends_on: None,
    };
    f.env.as_contract(&f.escrow.address, || {
        f.env
            .storage()
            .persistent()
            .set(&DataKey::Grant(grant_id), &bad);
    });
    let err = f
        .escrow
        .try_locked_amount(&grant_id)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::Overflow);
}

#[test]
fn cancel_grant_of_malformed_stored_grant_cannot_drain_the_escrow() {
    let f = setup();
    let grant_id = f.create();
    let bad = Grant {
        sponsor: f.sponsor.clone(),
        beneficiary: f.beneficiary.clone(),
        institution: f.institution.clone(),
        token: f.token.address.clone(),
        term_amount: i128::MAX,
        terms_total: 2,
        next_term: 0,
        status: GrantStatus::Active,
        created_at: 0,
        total_released: 0,
        total_refunded: 0,
        total_disputed: 0,
        dispute_window: WINDOW,
        depends_on: None,
    };
    f.env.as_contract(&f.escrow.address, || {
        f.env
            .storage()
            .persistent()
            .set(&DataKey::Grant(grant_id), &bad);
    });
    // cancel_grant pays each remaining term before it sums them, so the token
    // contract rejects the impossible transfer before the sum can overflow:
    // the Overflow guard on that sum is unreachable from here. What matters is
    // the outcome, so assert that -- the call fails and the escrow keeps every
    // stroop. A cross-contract failure arrives as the token's own error code,
    // which decodes into EscrowError by raw discriminant and so names a
    // variant that means nothing here; only that it failed is meaningful.
    let held = f.token.balance(&f.escrow.address);
    assert!(f.escrow.try_cancel_grant(&grant_id).is_err());
    assert_eq!(f.token.balance(&f.escrow.address), held);
    assert_eq!(
        f.escrow.get_grant(&grant_id).status,
        GrantStatus::Active,
        "a failed cancellation must not move the grant out of Active"
    );
}

// ----- end-to-end integration ----------------------------------------------

/// Drives the full cross-contract lifecycle: register -> verify -> create ->
/// attest -> suspend -> dispute -> resolve(refund). Proves a suspended
/// institution's term unwinds to a sponsor refund with funds never stranded.
#[test]
fn end_to_end_mid_grant_suspension_refunds_without_stranding_funds() {
    let f = setup();
    let grant_id = f.create();
    let total = TERM_AMOUNT * i128::from(TERMS);
    assert_eq!(f.token.balance(&f.escrow.address), total);

    f.attest_and_wait(grant_id, 0);
    f.escrow.release_term(&grant_id, &0);
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);

    f.escrow.attest_term(&grant_id, &1, &None);
    f.registry.suspend(&f.institution);

    f.escrow.dispute_term(&grant_id, &1);
    f.escrow.resolve_dispute(&grant_id, &1, &false);

    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
    let sponsor_after_dispute = SPONSOR_FUNDING - total + TERM_AMOUNT; // funded minus term0 paid, plus term1 refunded
    assert_eq!(f.token.balance(&f.sponsor), sponsor_after_dispute);
    assert_eq!(
        f.escrow.get_term(&grant_id, &1).status,
        TermStatus::Refunded
    );
    assert_eq!(f.escrow.get_grant(&grant_id).next_term, 2);
    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Active);

    f.escrow.cancel_grant(&grant_id);

    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Cancelled);
    assert_eq!(f.token.balance(&f.sponsor), SPONSOR_FUNDING - TERM_AMOUNT);
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
    assert_eq!(f.token.balance(&f.escrow.address), 0);
    assert_eq!(f.escrow.locked_amount(&grant_id), 0);
}

fn has_event<T: soroban_sdk::events::Event>(env: &Env, contract: &Address, event: &T) -> bool {
    let expected = event.to_xdr(env, contract);
    env.events().all().events().iter().any(|e| e == &expected)
}

// ----- wrong-signer authorisation ------------------------------------------
#[test]
fn attest_rejects_a_wrong_signer() {
    let f = setup();
    let grant_id = f.create();
    let wrong = Address::generate(&f.env);

    f.sign_only(&wrong, "attest_term", (grant_id, 0u32).into_val(&f.env));

    assert!(
        f.escrow.try_attest_term(&grant_id, &0, &None).is_err(),
        "a signature from a third party must not attest a term"
    );
    assert_eq!(f.escrow.get_term(&grant_id, &0).status, TermStatus::Pending);
}
#[test]
fn dispute_rejects_a_wrong_signer() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    let wrong = Address::generate(&f.env);

    f.sign_only(&wrong, "dispute_term", (grant_id, 0u32).into_val(&f.env));

    assert!(
        f.escrow.try_dispute_term(&grant_id, &0).is_err(),
        "a signature from a third party must not dispute a term"
    );
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Attested
    );
}

#[test]
fn cancel_rejects_a_wrong_signer() {
    let f = setup();
    let grant_id = f.create();
    let wrong = Address::generate(&f.env);

    f.sign_only(&wrong, "cancel_grant", (grant_id,).into_val(&f.env));

    assert!(
        f.escrow.try_cancel_grant(&grant_id).is_err(),
        "a signature from a third party must not cancel a grant"
    );
    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Active);
}
#[test]
fn sweep_mixed_batch_settles_exactly_the_due_grants() {
    let f = setup();
    let due = f.create();

    // A second school whose grant will be blocked by suspension.
    let suspended_school = Address::generate(&f.env);
    let suspended_payout = Address::generate(&f.env);
    f.registry.register(
        &suspended_school,
        &suspended_payout,
        &String::from_str(&f.env, "Suspended College"),
        &String::from_str(&f.env, "NG"),
    );
    f.registry.submit_documentation(
        &suspended_school,
        &String::from_str(&f.env, "sha256:kyb-pack"),
    );
    f.registry.begin_verification(&suspended_school);
    f.registry.verify(&suspended_school);
    let blocked = f.escrow.create_grant(
        &f.sponsor,
        &f.beneficiary,
        &suspended_school,
        &f.token.address,
        &TERM_AMOUNT,
        &TERMS,
        &None,
    );

    // Both grants are attested before the clock moves, so both are due.
    f.escrow.attest_term(&due, &0, &None);
    f.escrow.attest_term(&blocked, &0, &None);
    f.advance(WINDOW + 1);

    // Attested after the clock moved: still inside its dispute window.
    let inside_window = f.create();
    f.escrow.attest_term(&inside_window, &0, &None);

    // Cancelled before this batch runs.
    let cancelled = f.create();
    f.escrow.cancel_grant(&cancelled);

    // Fraud found at the second school after it had already attested.
    f.registry.suspend(&suspended_school);

    // Mix all five kinds in one batch. 999 is unknown.
    let ids = vec![&f.env, due, inside_window, cancelled, 999, blocked];
    let released = f.escrow.sweep(&ids);

    assert_eq!(released, 1, "only the one due grant settles");
    assert_eq!(f.escrow.get_term(&due, &0).status, TermStatus::Released);
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);

    assert_eq!(
        f.escrow.get_term(&inside_window, &0).status,
        TermStatus::Attested
    );
    assert_eq!(
        f.escrow.get_grant(&cancelled).status,
        GrantStatus::Cancelled
    );
    assert_eq!(f.escrow.get_term(&blocked, &0).status, TermStatus::Attested);
    assert_eq!(f.token.balance(&suspended_payout), 0);
}

// ----- token validation and operator rotation -------------------------------

#[test]
fn create_grant_rejects_a_non_contract_token_without_moving_funds() {
    let f = setup();
    let not_a_contract = Address::generate(&f.env);
    let err = f
        .escrow
        .try_create_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &not_a_contract,
            &TERM_AMOUNT,
            &TERMS,
            &None,
        )
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::InvalidToken);
    assert_eq!(f.escrow.next_grant_id(), 0);
    assert_eq!(f.token.balance(&f.sponsor), SPONSOR_FUNDING);
    assert_eq!(f.token.balance(&f.escrow.address), 0);
}

#[test]
fn create_grant_rejects_a_contract_that_is_not_a_token() {
    let f = setup();
    // The registry is a deployed contract, but it does not answer the
    // SEP-41 token interface.
    let err = f
        .escrow
        .try_create_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.registry.address,
            &TERM_AMOUNT,
            &TERMS,
            &None,
        )
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::InvalidToken);
    assert_eq!(f.escrow.next_grant_id(), 0);
    assert_eq!(f.token.balance(&f.sponsor), SPONSOR_FUNDING);
}

#[test]
fn multi_token_grant_rejects_any_invalid_token_before_transferring() {
    let f = setup();
    let not_a_contract = Address::generate(&f.env);
    let err = f
        .escrow
        .try_create_multi_token_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &vec![&f.env, f.token.address.clone(), not_a_contract],
            &vec![&f.env, TERM_AMOUNT, TERM_AMOUNT],
        )
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::InvalidToken);
    assert_eq!(f.escrow.next_grant_id(), 0);
    // The valid first token was not pulled either.
    assert_eq!(f.token.balance(&f.sponsor), SPONSOR_FUNDING);
    assert_eq!(f.token.balance(&f.escrow.address), 0);
}

#[test]
fn rotated_operator_attests_and_payout_is_unchanged() {
    let f = setup();
    let grant_id = f.create();
    let new_operator = Address::generate(&f.env);
    f.registry.propose_operator(&f.institution, &new_operator);
    f.registry.accept_operator(&f.institution);
    assert_eq!(f.registry.operator_of(&f.institution), new_operator);
    assert_eq!(f.registry.payout_of(&f.institution), f.school_payout);

    // The institution address itself no longer attests once the operator
    // key has rotated away from it.
    f.sign_only(
        &f.institution,
        "attest_term",
        vec![
            &f.env,
            grant_id.into_val(&f.env),
            0u32.into_val(&f.env),
            None::<String>.into_val(&f.env),
        ],
    );
    assert!(f.escrow.try_attest_term(&grant_id, &0, &None).is_err());
    assert_eq!(f.escrow.get_term(&grant_id, &0).status, TermStatus::Pending);

    // The new operator attests; funds still land at the payout address.
    f.sign_only(
        &new_operator,
        "attest_term",
        vec![
            &f.env,
            grant_id.into_val(&f.env),
            0u32.into_val(&f.env),
            None::<String>.into_val(&f.env),
        ],
    );
    f.escrow.attest_term(&grant_id, &0, &None);
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Attested
    );

    f.env.mock_all_auths();
    f.advance(WINDOW + 1);
    f.escrow.release_term(&grant_id, &0);
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
    assert_eq!(f.token.balance(&new_operator), 0);
}

// ----- clone grant ----------------------------------------------------------

#[test]
fn clone_grant_copies_term_structure_and_funds_from_the_new_sponsor() {
    let f = setup();
    let source_id = f.create();

    let new_sponsor = Address::generate(&f.env);
    let new_institution = Address::generate(&f.env);
    let new_payout = Address::generate(&f.env);
    let total = TERM_AMOUNT * i128::from(TERMS);

    token::StellarAssetClient::new(&f.env, &f.token.address).mint(&new_sponsor, &total);
    f.registry.register(
        &new_institution,
        &new_payout,
        &String::from_str(&f.env, "Kigali Arts College"),
        &String::from_str(&f.env, "RW"),
    );
    f.registry.submit_documentation(
        &new_institution,
        &String::from_str(&f.env, "sha256:kyb-pack"),
    );
    f.registry.begin_verification(&new_institution);
    f.registry.verify(&new_institution);

    let clone_id = f
        .escrow
        .clone_grant(&source_id, &new_sponsor, &new_institution);

    assert_ne!(clone_id, source_id);
    let clone = f.escrow.get_grant(&clone_id);
    assert_eq!(clone.sponsor, new_sponsor);
    assert_eq!(clone.beneficiary, f.beneficiary);
    assert_eq!(clone.institution, new_institution);
    assert_eq!(clone.token, f.token.address);
    assert_eq!(clone.term_amount, TERM_AMOUNT);
    assert_eq!(clone.terms_total, TERMS);
    assert_eq!(clone.next_term, 0);
    assert_eq!(clone.status, GrantStatus::Active);

    assert_eq!(f.token.balance(&new_sponsor), 0);
    assert_eq!(f.token.balance(&f.escrow.address), total * 2);
    assert_eq!(
        f.escrow.beneficiary_grants(&f.beneficiary),
        vec![&f.env, source_id, clone_id]
    );

    let source = f.escrow.get_grant(&source_id);
    assert_eq!(source.next_term, 0);
}

#[test]
fn clone_grant_starts_a_fresh_term_timeline() {
    let f = setup();
    let source_id = f.create();
    f.attest_and_wait(source_id, 0);
    f.escrow.release_term(&source_id, &0);

    let new_sponsor = Address::generate(&f.env);
    let total = TERM_AMOUNT * i128::from(TERMS);
    token::StellarAssetClient::new(&f.env, &f.token.address).mint(&new_sponsor, &total);

    let clone_id = f
        .escrow
        .clone_grant(&source_id, &new_sponsor, &f.institution);

    assert_eq!(f.escrow.get_grant(&source_id).next_term, 1);
    assert_eq!(f.escrow.get_grant(&clone_id).next_term, 0);
    assert_eq!(f.escrow.releasable_terms(&clone_id), TERMS);
}

// ----- configurable batch limits -------------------------------------------

#[test]
fn admin_can_lower_the_batch_limit_and_it_is_enforced() {
    let f = setup();
    f.escrow.set_max_batch_size(&2);
    assert_eq!(f.escrow.get_config().max_batch_size, 2);

    let ids = vec![&f.env, 0u64, 1u64, 2u64];
    let err = f.escrow.try_sweep(&ids).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::BatchTooLarge);
    let err = f.escrow.try_settleable(&ids).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::BatchTooLarge);

    let allowed = vec![&f.env, 0u64, 1u64];
    assert_eq!(f.escrow.sweep(&allowed), 0);
    assert!(f.escrow.settleable(&allowed).is_empty());
}

#[test]
fn batch_limit_never_exceeds_the_hard_ceiling() {
    let f = setup();
    // The configured limit starts at MAX_SWEEP and may be raised only as
    // far as MAX_BATCH_SIZE_CEILING, the bound compiled into the contract.
    assert_eq!(f.escrow.get_config().max_batch_size, MAX_SWEEP);
    const { assert!(MAX_SWEEP <= MAX_BATCH_SIZE_CEILING) };

    let err = f
        .escrow
        .try_set_max_batch_size(&(MAX_BATCH_SIZE_CEILING + 1))
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::InvalidBatchSize);
    // A rejected change leaves the configured limit untouched.
    assert_eq!(f.escrow.get_config().max_batch_size, MAX_SWEEP);
}

// ----- lazy derived totals --------------------------------------------------

#[test]
fn lazy_total_views_track_released_and_releasable_terms() {
    let f = setup();
    let grant_id = f.create();
    f.attest_and_wait(grant_id, 0);
    f.escrow.release_term(&grant_id, &0);

    assert_eq!(f.escrow.total_released(&grant_id), TERM_AMOUNT);
    assert_eq!(f.escrow.total_refunded(&grant_id), 0);
    assert_eq!(f.escrow.total_disputed(&grant_id), 0);
    assert_eq!(f.escrow.releasable_terms(&grant_id), TERMS - 1);

    let grant = f.escrow.get_grant(&grant_id);
    assert_eq!(grant.total_released, TERM_AMOUNT);
    assert_eq!(grant.total_refunded, 0);
}

#[test]
fn lazy_total_views_include_dispute_refunds_and_cancellation() {
    let f = setup();
    let grant_id = f.create();

    f.escrow.attest_term(&grant_id, &0, &None);
    f.escrow.dispute_term(&grant_id, &0);
    f.escrow.resolve_dispute(&grant_id, &0, &false);
    assert_eq!(f.escrow.total_refunded(&grant_id), TERM_AMOUNT);
    assert_eq!(f.escrow.total_disputed(&grant_id), TERM_AMOUNT);

    f.escrow.cancel_grant(&grant_id);
    assert_eq!(f.escrow.total_released(&grant_id), 0);
    assert_eq!(
        f.escrow.total_refunded(&grant_id),
        TERM_AMOUNT * i128::from(TERMS)
    );
    assert_eq!(f.escrow.total_disputed(&grant_id), TERM_AMOUNT);
    assert_eq!(f.escrow.releasable_terms(&grant_id), 0);
}
