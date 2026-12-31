//! Milestone ordering across grants.
//!
//! A grant created with a predecessor may not attest any term until that
//! predecessor has released every term of its own, so the phases of a
//! multi-year programme settle in the order the sponsor funded them.

use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
use soroban_sdk::{
    testutils::{Address as _, Ledger as _},
    token, Address, Env, String, Vec,
};
use tuition_escrow::{EscrowError, GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};

const TERM_AMOUNT: i128 = 50_0000000;
const WINDOW: u64 = 7 * 24 * 60 * 60;
const FUNDING: i128 = 100_000_000_000;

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

    fn create_dependent(&self, terms_total: u32, depends_on: u64) -> u64 {
        self.escrow.create_dependent_grant(
            &self.sponsor,
            &self.beneficiary,
            &self.institution,
            &self.token.address,
            &TERM_AMOUNT,
            &terms_total,
            &None,
            &depends_on,
        )
    }

    /// Attests a term, waits out the dispute window and releases it.
    fn settle_term(&self, grant_id: u64, term_index: u32) {
        self.escrow.attest_term(&grant_id, &term_index, &None);
        self.advance(WINDOW + 1);
        self.escrow.release_term(&grant_id, &term_index);
    }

    fn settle_grant(&self, grant_id: u64, terms_total: u32) {
        for term_index in 0..terms_total {
            self.settle_term(grant_id, term_index);
        }
    }
}

#[test]
fn dependent_grant_is_funded_up_front_but_cannot_attest_yet() {
    let f = setup();
    let phase_one = f.create(1);
    let phase_two = f.create_dependent(1, phase_one);

    // Funding is not deferred: phase two is collateralised the moment it exists.
    assert_eq!(f.token.balance(&f.escrow.address), TERM_AMOUNT * 2);
    assert_eq!(
        f.escrow.get_grant(&phase_two).depends_on,
        Some(phase_one),
        "the dependency link is recorded on the grant"
    );
    assert_eq!(f.escrow.get_grant(&phase_one).depends_on, None);

    let err = f
        .escrow
        .try_attest_term(&phase_two, &0, &None)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, EscrowError::DependencyNotReleased);
}

#[test]
fn attestation_unlocks_once_the_predecessor_releases_its_last_term() {
    let f = setup();
    let phase_one = f.create(2);
    let phase_two = f.create_dependent(2, phase_one);

    // Halfway through the predecessor the dependent grant is still locked.
    f.settle_term(phase_one, 0);
    assert_eq!(
        f.escrow
            .try_attest_term(&phase_two, &0, &None)
            .err()
            .unwrap()
            .unwrap(),
        EscrowError::DependencyNotReleased
    );

    f.settle_term(phase_one, 1);
    assert_eq!(
        f.escrow.get_grant(&phase_one).status,
        GrantStatus::Completed
    );

    f.escrow.attest_term(&phase_two, &0, &None);
    assert_eq!(
        f.escrow.get_term(&phase_two, &0).status,
        TermStatus::Attested
    );
}

#[test]
fn dependency_chain_unlocks_phase_by_phase() {
    let f = setup();
    let phase_one = f.create(1);
    let phase_two = f.create_dependent(1, phase_one);
    let phase_three = f.create_dependent(1, phase_two);

    // Nothing unlocks out of order: phase three needs phase two completed,
    // which in turn needs phase one completed.
    assert_eq!(
        f.escrow
            .try_attest_term(&phase_three, &0, &None)
            .err()
            .unwrap()
            .unwrap(),
        EscrowError::DependencyNotReleased
    );

    f.settle_grant(phase_one, 1);
    assert_eq!(
        f.escrow
            .try_attest_term(&phase_three, &0, &None)
            .err()
            .unwrap()
            .unwrap(),
        EscrowError::DependencyNotReleased,
        "phase three stays locked while phase two is unfinished"
    );

    f.settle_grant(phase_two, 1);
    f.escrow.attest_term(&phase_three, &0, &None);

    f.advance(WINDOW + 1);
    f.escrow.release_term(&phase_three, &0);
    assert_eq!(
        f.escrow.get_grant(&phase_three).status,
        GrantStatus::Completed
    );
}

#[test]
fn a_cancelled_predecessor_leaves_the_dependent_grant_locked_until_the_sponsor_cancels_it() {
    let f = setup();
    let phase_one = f.create(1);
    let phase_two = f.create_dependent(1, phase_one);

    f.escrow.cancel_grant(&phase_one);
    assert_eq!(
        f.escrow
            .try_attest_term(&phase_two, &0, &None)
            .err()
            .unwrap()
            .unwrap(),
        EscrowError::DependencyNotReleased
    );

    // The sponsor's way out of a dead dependency is to withdraw the remainder.
    f.escrow.cancel_grant(&phase_two);
    assert_eq!(
        f.escrow.get_grant(&phase_two).status,
        GrantStatus::Cancelled
    );
    assert_eq!(f.token.balance(&f.sponsor), FUNDING);
    assert_eq!(f.token.balance(&f.escrow.address), 0);
}

#[test]
fn dependent_grant_rejects_a_dependency_that_does_not_resolve() {
    let f = setup();

    // The very first grant has id 0, so pointing it at id 0 would be a
    // self-dependency.
    let self_reference = f
        .escrow
        .try_create_dependent_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &TERM_AMOUNT,
            &1,
            &None,
            &0,
        )
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(self_reference, EscrowError::InvalidDependency);

    let unknown = f
        .escrow
        .try_create_dependent_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &TERM_AMOUNT,
            &1,
            &None,
            &7,
        )
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(unknown, EscrowError::InvalidDependency);

    // A cancelled predecessor is refused outright: it can never complete.
    let cancelled = f.create(1);
    f.escrow.cancel_grant(&cancelled);
    let on_cancelled = f
        .escrow
        .try_create_dependent_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &TERM_AMOUNT,
            &1,
            &None,
            &cancelled,
        )
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(on_cancelled, EscrowError::InvalidDependency);

    // Nor can a dependency name a grant that no longer exists at all.
    f.escrow.prune(&Vec::from_array(&f.env, [cancelled]));
    let on_pruned = f
        .escrow
        .try_create_dependent_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &TERM_AMOUNT,
            &1,
            &None,
            &cancelled,
        )
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(on_pruned, EscrowError::InvalidDependency);
}

#[test]
fn an_archived_predecessor_still_unlocks_its_dependent_grant() {
    let f = setup();
    let phase_one = f.create(1);
    let phase_two = f.create_dependent(1, phase_one);

    f.settle_grant(phase_one, 1);
    assert_eq!(f.escrow.archive(&Vec::from_array(&f.env, [phase_one])), 1);
    assert_eq!(
        f.escrow.get_archived_grant(&phase_one).status,
        GrantStatus::Completed
    );

    // Cold storage keeps the milestone proof, so the chain still resolves.
    f.escrow.attest_term(&phase_two, &0, &None);
    assert_eq!(
        f.escrow.get_term(&phase_two, &0).status,
        TermStatus::Attested
    );
}

#[test]
fn a_term_cannot_be_attested_before_the_previous_term_is_released() {
    let f = setup();
    let grant_id = f.create(2);

    let skipping = f
        .escrow
        .try_attest_term(&grant_id, &1, &None)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(skipping, EscrowError::OutOfOrderTerm);

    f.escrow.attest_term(&grant_id, &0, &None);
    let not_yet_released = f
        .escrow
        .try_attest_term(&grant_id, &1, &None)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(not_yet_released, EscrowError::OutOfOrderTerm);

    f.advance(WINDOW + 1);
    f.escrow.release_term(&grant_id, &0);
    f.escrow.attest_term(&grant_id, &1, &None);
    assert_eq!(
        f.escrow.get_term(&grant_id, &1).status,
        TermStatus::Attested
    );
}

#[test]
fn a_refunded_term_still_counts_as_settled_for_a_dependent_grant() {
    let f = setup();
    let phase_one = f.create(2);
    let phase_two = f.create_dependent(1, phase_one);

    f.escrow.attest_term(&phase_one, &0, &None);
    f.escrow.dispute_term(&phase_one, &0);
    f.escrow.resolve_dispute(&phase_one, &0, &false);

    // One term refunded, one released: the predecessor is still finished.
    f.settle_term(phase_one, 1);
    assert_eq!(
        f.escrow.get_grant(&phase_one).status,
        GrantStatus::Completed
    );
    assert_eq!(f.escrow.get_grant(&phase_one).total_refunded, TERM_AMOUNT);

    f.escrow.attest_term(&phase_two, &0, &None);
    f.advance(WINDOW + 1);
    f.escrow.release_term(&phase_two, &0);
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT * 2);
}
