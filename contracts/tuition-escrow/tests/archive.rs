//! Cold storage for finished grants.
//!
//! Archiving removes a finished grant and its per-term records from hot state
//! and leaves a single compact record behind, so the working set stays small
//! without losing the on-chain proof that the grant settled.

use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
use soroban_sdk::{
    testutils::{Address as _, Ledger as _},
    token, Address, Env, String, Vec,
};
use tuition_escrow::{EscrowError, GrantStatus, TuitionEscrow, TuitionEscrowClient};

const TERM_AMOUNT: i128 = 50_0000000;
const WINDOW: u64 = 7 * 24 * 60 * 60;
const FUNDING: i128 = 100_000_000_000;
/// One past the contract's `MAX_ARCHIVE` cap.
const OVER_CAP: u32 = 11;

struct Fixture {
    env: Env,
    escrow: TuitionEscrowClient<'static>,
    token: token::TokenClient<'static>,
    sponsor: Address,
    beneficiary: Address,
    institution: Address,
    school_payout: Address,
}

fn setup() -> Fixture {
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
    // Reputation reports are only accepted from an escrow the registry knows.
    registry.set_escrow(&escrow_id);

    let sac = env.register_stellar_asset_contract_v2(token_admin);
    let token_id = sac.address();
    token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &FUNDING);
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
        token: token::TokenClient::new(&env, &token_id),
        sponsor,
        beneficiary,
        institution,
        school_payout,
    }
}

impl Fixture {
    fn advance(&self, seconds: u64) {
        let now = self.env.ledger().timestamp();
        self.env.ledger().with_mut(|l| l.timestamp = now + seconds);
    }

    fn create(&self, terms_total: u32) -> u64 {
        self.escrow.create_grant(
            &self.sponsor,
            &self.beneficiary,
            &self.institution,
            &self.token.address,
            &TERM_AMOUNT,
            &terms_total,
            &None,
        )
    }

    fn settle_grant(&self, grant_id: u64, terms_total: u32) {
        for term_index in 0..terms_total {
            self.escrow.attest_term(&grant_id, &term_index, &None);
            self.advance(WINDOW + 1);
            self.escrow.release_term(&grant_id, &term_index);
        }
    }

    fn archive(&self, grant_ids: &[u64]) -> u32 {
        let mut batch = Vec::new(&self.env);
        for grant_id in grant_ids {
            batch.push_back(*grant_id);
        }
        self.escrow.archive(&batch)
    }
}

#[test]
fn archiving_a_completed_grant_replaces_hot_state_with_a_compact_record() {
    let f = setup();
    let grant_id = f.create(2);
    f.settle_grant(grant_id, 2);

    assert_eq!(f.archive(&[grant_id]), 1);

    // The live record and its term entries are gone.
    assert_eq!(
        f.escrow.try_get_grant(&grant_id).err().unwrap().unwrap(),
        EscrowError::GrantNotFound
    );
    assert_eq!(
        f.escrow.try_get_term(&grant_id, &0).err().unwrap().unwrap(),
        EscrowError::GrantNotFound
    );

    let archived = f.escrow.get_archived_grant(&grant_id);
    assert_eq!(archived.status, GrantStatus::Completed);
    assert_eq!(archived.sponsor, f.sponsor);
    assert_eq!(archived.beneficiary, f.beneficiary);
    assert_eq!(archived.institution, f.institution);
    assert_eq!(archived.term_amount, TERM_AMOUNT);
    assert_eq!(archived.terms_total, 2);
    assert_eq!(archived.total_released, TERM_AMOUNT * 2);
    assert_eq!(archived.total_refunded, 0);
    assert_eq!(archived.archived_at, f.env.ledger().timestamp());
}

#[test]
fn archiving_a_cancelled_grant_keeps_the_refund_totals() {
    let f = setup();
    let grant_id = f.create(3);
    f.settle_grant(grant_id, 1);
    f.escrow.cancel_grant(&grant_id);
    let cancelled = f.escrow.get_grant(&grant_id);

    assert_eq!(f.archive(&[grant_id]), 1);

    let archived = f.escrow.get_archived_grant(&grant_id);
    assert_eq!(archived.status, GrantStatus::Cancelled);
    assert_eq!(archived.total_released, cancelled.total_released);
    assert_eq!(archived.total_refunded, TERM_AMOUNT * 2);
}

#[test]
fn archiving_skips_active_and_unknown_grants() {
    let f = setup();
    let active = f.create(1);

    assert_eq!(f.archive(&[active]), 0);
    assert_eq!(f.archive(&[999]), 0);

    // The active grant is untouched, so it can still be worked.
    assert_eq!(f.escrow.get_grant(&active).status, GrantStatus::Active);
    assert_eq!(
        f.escrow
            .try_get_archived_grant(&active)
            .err()
            .unwrap()
            .unwrap(),
        EscrowError::GrantNotArchived
    );
}

#[test]
fn archiving_twice_is_a_no_op() {
    let f = setup();
    let grant_id = f.create(1);
    f.settle_grant(grant_id, 1);

    assert_eq!(f.archive(&[grant_id]), 1);
    assert_eq!(f.archive(&[grant_id]), 0);
    assert_eq!(
        f.escrow.get_archived_grant(&grant_id).status,
        GrantStatus::Completed
    );
}

#[test]
fn archiving_rejects_a_batch_over_the_cap() {
    let f = setup();
    let mut batch = Vec::new(&f.env);
    for _ in 0..OVER_CAP {
        batch.push_back(0_u64);
    }

    let err = f.escrow.try_archive(&batch).err().unwrap().unwrap();
    assert_eq!(err, EscrowError::BatchTooLarge);
}

#[test]
fn archiving_removes_the_grant_from_the_beneficiary_index() {
    let f = setup();
    let first = f.create(1);
    let second = f.create(1);
    f.settle_grant(first, 1);

    assert_eq!(
        f.escrow.beneficiary_grants(&f.beneficiary),
        Vec::from_array(&f.env, [first, second])
    );
    assert_eq!(f.archive(&[first]), 1);
    assert_eq!(
        f.escrow.beneficiary_grants(&f.beneficiary),
        Vec::from_array(&f.env, [second])
    );
}

#[test]
fn an_archived_grant_keeps_the_settlement_summary_readable() {
    let f = setup();
    let grant_id = f.create(1);
    f.settle_grant(grant_id, 1);

    f.archive(&[grant_id]);

    // Nothing left in escrow, and the archived record still proves the payout.
    assert_eq!(f.token.balance(&f.escrow.address), 0);
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
    let archived = f.escrow.get_archived_grant(&grant_id);
    assert_eq!(
        archived.total_released,
        archived.term_amount * i128::from(archived.terms_total)
    );
    assert_eq!(archived.total_disputed, 0);
}
