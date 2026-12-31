use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
use proptest::prelude::*;
use soroban_sdk::{
    testutils::{Address as _, EnvTestConfig, Ledger as _},
    token, Address, Env, String, Vec,
};
use tuition_escrow::{GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};

const WINDOW: u64 = 7 * 24 * 60 * 60;
const SPONSOR_FUNDING: i128 = 10_000_000_000;

#[derive(Clone, Debug)]
enum Action {
    Attest(usize),
    Release(usize),
    Dispute(usize),
    ResolveRelease(usize),
    ResolveRefund(usize),
    Cancel(usize),
    SweepAll,
    SuspendFirstInstitution,
    VerifyFirstInstitution,
    PassWindow,
    Tick,
}

fn action_strategy() -> impl Strategy<Value = Action> {
    prop_oneof![
        3 => (0usize..3).prop_map(Action::Attest),
        3 => (0usize..3).prop_map(Action::Release),
        2 => (0usize..3).prop_map(Action::Dispute),
        1 => (0usize..3).prop_map(Action::ResolveRelease),
        1 => (0usize..3).prop_map(Action::ResolveRefund),
        1 => (0usize..3).prop_map(Action::Cancel),
        2 => Just(Action::SweepAll),
        1 => Just(Action::SuspendFirstInstitution),
        1 => Just(Action::VerifyFirstInstitution),
        3 => Just(Action::PassWindow),
        2 => Just(Action::Tick),
    ]
}

struct Fixture {
    env: Env,
    registry: InstitutionRegistryClient<'static>,
    escrow: TuitionEscrowClient<'static>,
    token: token::TokenClient<'static>,
    institutions: [Address; 2],
    grants: [u64; 3],
    escrow_address: Address,
}

fn register_and_verify(
    env: &Env,
    registry: &InstitutionRegistryClient,
    institution: &Address,
    payout: &Address,
    name: &str,
) {
    registry.register(
        institution,
        payout,
        &String::from_str(env, name),
        &String::from_str(env, "RW"),
    );
    registry.submit_documentation(institution, &String::from_str(env, "sha256:kyb-pack"));
    registry.begin_verification(institution);
    registry.verify(institution);
}

fn setup(shapes: [(i128, u32); 3]) -> Fixture {
    let env = Env::new_with_config(EnvTestConfig {
        capture_snapshot_at_drop: false,
    });
    env.mock_all_auths();

    let registry_admin = Address::generate(&env);
    let escrow_admin = Address::generate(&env);
    let sponsors = [Address::generate(&env), Address::generate(&env)];
    let beneficiary = Address::generate(&env);
    let institutions = [Address::generate(&env), Address::generate(&env)];
    let payouts = [Address::generate(&env), Address::generate(&env)];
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
    let asset = token::StellarAssetClient::new(&env, &token_id);
    asset.mint(&sponsors[0], &SPONSOR_FUNDING);
    asset.mint(&sponsors[1], &SPONSOR_FUNDING);
    escrow.allow_token(&token_id);
    let token = token::TokenClient::new(&env, &token_id);

    register_and_verify(
        &env,
        &registry,
        &institutions[0],
        &payouts[0],
        "First School",
    );
    register_and_verify(
        &env,
        &registry,
        &institutions[1],
        &payouts[1],
        "Second School",
    );

    let mut grants = [0u64; 3];
    for (index, (term_amount, terms_total)) in shapes.iter().enumerate() {
        let sponsor = &sponsors[index % 2];
        let institution = &institutions[index % 2];
        grants[index] = escrow.create_grant(
            sponsor,
            &beneficiary,
            institution,
            &token_id,
            term_amount,
            terms_total,
            &None,
        );
    }

    let escrow_address = escrow.address.clone();
    Fixture {
        env,
        registry,
        escrow,
        token,
        institutions,
        grants,
        escrow_address,
    }
}

impl Fixture {
    fn add_to(env: &Env, timestamp: u64, seconds: u64) {
        env.ledger().with_mut(|l| l.timestamp = timestamp + seconds);
    }

    fn apply(&self, action: &Action) {
        match action {
            Action::Attest(index) => {
                let grant_id = self.grants[*index];
                let grant = self.escrow.get_grant(&grant_id);
                let term_index = grant.next_term.min(grant.terms_total.saturating_sub(1));
                let _ = self.escrow.try_attest_term(&grant_id, &term_index, &None);
            }
            Action::Release(index) => {
                let grant_id = self.grants[*index];
                let grant = self.escrow.get_grant(&grant_id);
                let term_index = grant.next_term.min(grant.terms_total.saturating_sub(1));
                let _ = self.escrow.try_release_term(&grant_id, &term_index);
            }
            Action::Dispute(index) => {
                let grant_id = self.grants[*index];
                let grant = self.escrow.get_grant(&grant_id);
                let term_index = grant.next_term.min(grant.terms_total.saturating_sub(1));
                let _ = self.escrow.try_dispute_term(&grant_id, &term_index);
            }
            Action::ResolveRelease(index) => {
                let grant_id = self.grants[*index];
                let grant = self.escrow.get_grant(&grant_id);
                let term_index = grant.next_term.min(grant.terms_total.saturating_sub(1));
                let _ = self
                    .escrow
                    .try_resolve_dispute(&grant_id, &term_index, &true);
            }
            Action::ResolveRefund(index) => {
                let grant_id = self.grants[*index];
                let grant = self.escrow.get_grant(&grant_id);
                let term_index = grant.next_term.min(grant.terms_total.saturating_sub(1));
                let _ = self
                    .escrow
                    .try_resolve_dispute(&grant_id, &term_index, &false);
            }
            Action::Cancel(index) => {
                let _ = self.escrow.try_cancel_grant(&self.grants[*index]);
            }
            Action::SweepAll => {
                let mut ids = Vec::new(&self.env);
                for grant_id in &self.grants {
                    ids.push_back(*grant_id);
                }
                let _ = self.escrow.try_sweep(&ids);
            }
            Action::SuspendFirstInstitution => {
                let _ = self.registry.try_suspend(&self.institutions[0]);
            }
            Action::VerifyFirstInstitution => {
                let _ = self.registry.try_verify(&self.institutions[0]);
            }
            Action::PassWindow => {
                Self::add_to(&self.env, self.env.ledger().timestamp(), WINDOW + 1);
            }
            Action::Tick => {
                Self::add_to(&self.env, self.env.ledger().timestamp(), 60);
            }
        }
    }

    fn assert_balance_invariant(&self, context: &str) {
        let next_grant_id = self.escrow.next_grant_id();
        let mut total_unreleased: i128 = 0;
        let mut total_locked: i128 = 0;

        for grant_id in 0..next_grant_id {
            let grant = self.escrow.get_grant(&grant_id);
            let expected = match grant.status {
                GrantStatus::Active => {
                    let mut unreleased_terms: u32 = 0;
                    for term_index in 0..grant.terms_total {
                        let term = self.escrow.get_term(&grant_id, &term_index);
                        if !matches!(term.status, TermStatus::Released | TermStatus::Refunded) {
                            unreleased_terms += 1;
                        }
                    }
                    grant.term_amount * i128::from(unreleased_terms)
                }
                // Every terminal status holds nothing: a completed grant paid
                // out, a cancelled one refunded, and a recovered one had its
                // remainder swept to the recovery recipient.
                GrantStatus::Completed | GrantStatus::Cancelled | GrantStatus::Recovered => 0,
            };

            let locked = self.escrow.locked_amount(&grant_id);
            assert_eq!(locked, expected, "{}", context);
            total_locked += locked;
            total_unreleased += expected;
        }

        let balance = self.token.balance(&self.escrow_address);
        assert_eq!(balance, total_unreleased, "{}", context);
        // The same invariant from the other side: what the contract reports as
        // locked, summed over every grant, is what it actually holds. The
        // accumulator was being filled and never checked.
        assert_eq!(balance, total_locked, "{}", context);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn multi_grant_escrow_balance_matches_unreleased_terms(
        amount_a in 1i128..500,
        terms_a in 1u32..5,
        amount_b in 1i128..500,
        terms_b in 1u32..5,
        amount_c in 1i128..500,
        terms_c in 1u32..5,
        actions in proptest::collection::vec(action_strategy(), 1..30),
    ) {
        let f = setup([(amount_a, terms_a), (amount_b, terms_b), (amount_c, terms_c)]);
        f.assert_balance_invariant("after setup");

        for (step, action) in actions.iter().enumerate() {
            f.apply(action);
            f.assert_balance_invariant(&format!("after step {} ({:?})", step, action));
        }
    }
}
