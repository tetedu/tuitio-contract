//! Sponsor portfolio aggregates.
//!
//! The portfolio is a running total maintained as grants move, so a dashboard
//! reads one entry instead of walking every grant a sponsor ever funded. These
//! tests check each transition and, at the end, that the totals still match a
//! full scan of the grant book.

use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
use soroban_sdk::{
    testutils::{Address as _, Ledger as _},
    token, Address, Env, String, Vec,
};
use tuition_escrow::{GrantStatus, SponsorPortfolio, TuitionEscrow, TuitionEscrowClient};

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

    fn settle_term(&self, grant_id: u64, term_index: u32) {
        self.escrow.attest_term(&grant_id, &term_index, &None);
        self.advance(WINDOW + 1);
        self.escrow.release_term(&grant_id, &term_index);
    }

    fn portfolio(&self) -> SponsorPortfolio {
        self.escrow.get_sponsor_portfolio(&self.sponsor)
    }

    /// Recomputes the aggregates straight from the grant records.
    fn scanned_portfolio(&self) -> SponsorPortfolio {
        let mut totals = SponsorPortfolio::empty();
        for grant_id in 0..self.escrow.next_grant_id() {
            let Ok(grant) = self.escrow.try_get_grant(&grant_id).unwrap() else {
                continue;
            };
            if grant.sponsor != self.sponsor {
                continue;
            }
            totals.total_funded += grant.term_amount * i128::from(grant.terms_total);
            totals.total_released += grant.total_released;
            totals.total_refunded += grant.total_refunded;
            totals.total_disputed += grant.total_disputed;
            match grant.status {
                GrantStatus::Active => totals.active_grants += 1,
                GrantStatus::Completed => totals.completed_grants += 1,
                GrantStatus::Cancelled => totals.cancelled_grants += 1,
                // SponsorPortfolio has no bucket for a recovered grant, and no
                // entry point can produce one today: the emergency-recovery
                // path is documented but not implemented. Fail loudly rather
                // than fold it into another bucket and misreport the totals.
                GrantStatus::Recovered => {
                    panic!("escrow produced GrantStatus::Recovered with no portfolio bucket")
                }
            }
        }
        totals
    }
}

#[test]
fn a_sponsor_that_never_funded_anything_reads_as_zero() {
    let f = setup();
    let stranger = Address::generate(&f.env);

    assert_eq!(
        f.escrow.get_sponsor_portfolio(&stranger),
        SponsorPortfolio::empty()
    );
}

#[test]
fn funding_and_release_are_accumulated_per_sponsor() {
    let f = setup();
    let first = f.create(2);
    let second = f.create(1);

    let after_funding = f.portfolio();
    assert_eq!(after_funding.total_funded, TERM_AMOUNT * 3);
    assert_eq!(after_funding.active_grants, 2);
    assert_eq!(after_funding.total_released, 0);

    f.settle_term(first, 0);

    let after_release = f.portfolio();
    assert_eq!(after_release.total_released, TERM_AMOUNT);
    assert_eq!(after_release.active_grants, 2);
    assert_eq!(after_release.total_funded, TERM_AMOUNT * 3);
    assert_eq!(after_release.pending_disputes, 0);
    let _ = second;
}

#[test]
fn a_disputed_term_shows_up_as_pending_until_the_admin_settles_it() {
    let f = setup();
    let grant_id = f.create(1);
    f.escrow.attest_term(&grant_id, &0, &None);
    f.escrow.dispute_term(&grant_id, &0);

    let disputed = f.portfolio();
    assert_eq!(disputed.pending_disputes, 1);
    assert_eq!(disputed.total_disputed, TERM_AMOUNT);
    assert_eq!(disputed.total_released, 0);

    f.escrow.resolve_dispute(&grant_id, &0, &false);

    let refunded = f.portfolio();
    assert_eq!(refunded.pending_disputes, 0);
    assert_eq!(refunded.total_refunded, TERM_AMOUNT);
    assert_eq!(refunded.cancelled_grants, 0);
    assert_eq!(refunded.completed_grants, 1);
}

#[test]
fn completion_and_cancellation_move_grants_out_of_the_active_bucket() {
    let f = setup();
    let completed = f.create(1);
    let cancelled = f.create(2);
    f.settle_term(completed, 0);
    f.escrow.cancel_grant(&cancelled);

    let portfolio = f.portfolio();
    assert_eq!(portfolio.active_grants, 0);
    assert_eq!(portfolio.completed_grants, 1);
    assert_eq!(portfolio.cancelled_grants, 1);
    assert_eq!(portfolio.total_released, TERM_AMOUNT);
    assert_eq!(portfolio.total_refunded, TERM_AMOUNT * 2);
    assert_eq!(portfolio.total_funded, TERM_AMOUNT * 3);
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
}

#[test]
fn archival_moves_a_finished_grant_into_the_archived_bucket() {
    let f = setup();
    let grant_id = f.create(1);
    f.settle_term(grant_id, 0);

    f.escrow.archive(&Vec::from_array(&f.env, [grant_id]));

    let portfolio = f.portfolio();
    assert_eq!(portfolio.archived_grants, 1);
    assert_eq!(portfolio.completed_grants, 0);
    assert_eq!(portfolio.active_grants, 0);
    // Lifetime money totals survive the move to cold storage.
    assert_eq!(portfolio.total_released, TERM_AMOUNT);
    assert_eq!(portfolio.total_funded, TERM_AMOUNT);
}

#[test]
fn portfolios_do_not_leak_between_sponsors() {
    let f = setup();
    f.create(1);
    let other_sponsor = Address::generate(&f.env);

    assert_eq!(
        f.escrow.get_sponsor_portfolio(&other_sponsor),
        SponsorPortfolio::empty()
    );
    assert_eq!(f.portfolio().total_funded, TERM_AMOUNT);
}

#[test]
fn the_running_totals_match_a_full_scan_of_the_grant_book() {
    let f = setup();
    let released = f.create(2);
    let disputed = f.create(1);
    let cancelled = f.create(3);

    f.settle_term(released, 0);
    f.settle_term(released, 1);

    f.escrow.attest_term(&disputed, &0, &None);
    f.escrow.dispute_term(&disputed, &0);
    f.escrow.resolve_dispute(&disputed, &0, &true);

    f.escrow.cancel_grant(&cancelled);

    assert_eq!(f.portfolio(), f.scanned_portfolio());

    // A second sponsor's grant must not disturb the first sponsor's totals.
    let other_sponsor = Address::generate(&f.env);
    token::StellarAssetClient::new(&f.env, &f.token.address).mint(&other_sponsor, &TERM_AMOUNT);
    f.escrow.create_grant(
        &other_sponsor,
        &f.beneficiary,
        &f.institution,
        &f.token.address,
        &TERM_AMOUNT,
        &1,
        &None,
    );
    assert_eq!(f.portfolio(), f.scanned_portfolio());
}
