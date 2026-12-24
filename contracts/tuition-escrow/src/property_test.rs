#![cfg(test)]
#![allow(clippy::inconsistent_digit_grouping)]

extern crate std;

use super::*;
use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
use proptest::prelude::*;
use soroban_sdk::{
    testutils::{Address as _, Ledger as _},
    token, Address, Env, String, Vec,
};

const TERM_AMOUNT: i128 = 50_0000000;
const WINDOW: u64 = 7 * 24 * 60 * 60;
const FUNDING: i128 = 1_000_000_0000000;

#[derive(Clone, Debug)]
enum Action {
    Create,
    Attest(usize),
    Release(usize),
    Dispute(usize),
    ResolveRelease(usize),
    ResolveRefund(usize),
    Cancel(usize),
    Sweep,
    PassWindow,
    Tick,
}

fn action_strategy() -> impl Strategy<Value = Action> {
    prop_oneof![
        1 => Just(Action::Create),
        3 => (0usize..4).prop_map(Action::Attest),
        3 => (0usize..4).prop_map(Action::Release),
        2 => (0usize..4).prop_map(Action::Dispute),
        1 => (0usize..4).prop_map(Action::ResolveRelease),
        1 => (0usize..4).prop_map(Action::ResolveRefund),
        1 => (0usize..4).prop_map(Action::Cancel),
        2 => Just(Action::Sweep),
        3 => Just(Action::PassWindow),
        2 => Just(Action::Tick),
    ]
}

struct ChaosWorld {
    env: Env,
    escrow: TuitionEscrowClient<'static>,
    registry: InstitutionRegistryClient<'static>,
    token: token::TokenClient<'static>,
    sponsor: Address,
    school_payout: Address,
    institution: Address,
    token_id: Address,
    escrow_address: Address,
    grants: std::vec::Vec<u64>,
    terms_total_map: std::vec::Vec<u32>,
    initial_funding: i128,
}

fn chaos_world(initial_terms: u32) -> ChaosWorld {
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
    token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &FUNDING);

    registry.register(
        &institution,
        &school_payout,
        &String::from_str(&env, "Chaos School"),
        &String::from_str(&env, "RW"),
    );
    registry.verify(&institution);

    let grant_id = escrow.create_grant(
        &sponsor,
        &beneficiary,
        &institution,
        &token_id,
        &TERM_AMOUNT,
        &initial_terms,
    );
    let token = token::TokenClient::new(&env, &token_id);

    ChaosWorld {
        env,
        escrow_address: escrow.address.clone(),
        escrow,
        registry,
        token,
        sponsor,
        school_payout,
        institution,
        token_id,
        grants: std::vec![grant_id],
        terms_total_map: std::vec![initial_terms],
        initial_funding: FUNDING,
    }
}

impl ChaosWorld {
    fn assert_conservation(&self) {
        let total = self.token.balance(&self.sponsor)
            + self.token.balance(&self.school_payout)
            + self.token.balance(&self.escrow_address);
        assert_eq!(
            total,
            self.initial_funding,
            "tokens were created or destroyed"
        );
    }

    fn assert_escrow_matches_liability(&self) {
        let mut expected_total: i128 = 0;
        for &grant_id in &self.grants {
            let grant = self.escrow.get_grant(&grant_id);
            let expected_grant = match grant.status {
                GrantStatus::Active => TERM_AMOUNT * i128::from(grant.terms_total - grant.next_term),
                _ => 0,
            };
            assert_eq!(self.escrow.locked_amount(&grant_id), expected_grant);
            expected_total += expected_grant;
        }
        assert_eq!(self.token.balance(&self.escrow_address), expected_total);
    }

    fn assert_terms_consistent(&self) {
        for (i, &grant_id) in self.grants.iter().enumerate() {
            let grant = self.escrow.get_grant(&grant_id);
            let terms_total = self.terms_total_map[i];
            for index in 0..terms_total {
                let term = self.escrow.get_term(&grant_id, &index);
                if index < grant.next_term {
                    assert!(matches!(term.status, TermStatus::Released | TermStatus::Refunded));
                } else if index > grant.next_term {
                    assert_eq!(term.status, TermStatus::Pending);
                }
            }
        }
    }

    fn apply(&mut self, action: &Action) {
        match action {
            Action::Create => {
                let beneficiary = Address::generate(&self.env);
                let terms_total = 3u32;
                let new_grant = self.escrow.create_grant(
                    &self.sponsor,
                    &beneficiary,
                    &self.institution,
                    &self.token_id,
                    &TERM_AMOUNT,
                    &terms_total,
                );
                self.grants.push(new_grant);
                self.terms_total_map.push(terms_total);
            }
            Action::Attest(idx) => {
                if let Some(&grant_id) = self.grants.get(*idx % self.grants.len()) {
                    let grant = self.escrow.get_grant(&grant_id);
                    let terms_total = self.terms_total_map[*idx % self.grants.len()];
                    let index = grant.next_term.min(terms_total.saturating_sub(1));
                    let _ = self.escrow.try_attest_term(&grant_id, &index);
                }
            }
            Action::Release(idx) => {
                if let Some(&grant_id) = self.grants.get(*idx % self.grants.len()) {
                    let grant = self.escrow.get_grant(&grant_id);
                    let terms_total = self.terms_total_map[*idx % self.grants.len()];
                    let index = grant.next_term.min(terms_total.saturating_sub(1));
                    let _ = self.escrow.try_release_term(&grant_id, &index);
                }
            }
            Action::Dispute(idx) => {
                if let Some(&grant_id) = self.grants.get(*idx % self.grants.len()) {
                    let grant = self.escrow.get_grant(&grant_id);
                    let terms_total = self.terms_total_map[*idx % self.grants.len()];
                    let index = grant.next_term.min(terms_total.saturating_sub(1));
                    let _ = self.escrow.try_dispute_term(&grant_id, &index);
                }
            }
            Action::ResolveRelease(idx) => {
                if let Some(&grant_id) = self.grants.get(*idx % self.grants.len()) {
                    let grant = self.escrow.get_grant(&grant_id);
                    let terms_total = self.terms_total_map[*idx % self.grants.len()];
                    let index = grant.next_term.min(terms_total.saturating_sub(1));
                    let _ = self.escrow.try_resolve_dispute(&grant_id, &index, &true);
                }
            }
            Action::ResolveRefund(idx) => {
                if let Some(&grant_id) = self.grants.get(*idx % self.grants.len()) {
                    let grant = self.escrow.get_grant(&grant_id);
                    let terms_total = self.terms_total_map[*idx % self.grants.len()];
                    let index = grant.next_term.min(terms_total.saturating_sub(1));
                    let _ = self.escrow.try_resolve_dispute(&grant_id, &index, &false);
                }
            }
            Action::Cancel(idx) => {
                if let Some(&grant_id) = self.grants.get(*idx % self.grants.len()) {
                    let _ = self.escrow.try_cancel_grant(&grant_id);
                }
            }
            Action::Sweep => {
                let mut vec = Vec::new(&self.env);
                for &g in &self.grants {
                    vec.push_back(g);
                }
                let _ = self.escrow.try_sweep(&vec);
            }
            Action::PassWindow => {
                let now = self.env.ledger().timestamp();
                self.env.ledger().with_mut(|l| l.timestamp = now + WINDOW + 1);
            }
            Action::Tick => {
                let now = self.env.ledger().timestamp();
                self.env.ledger().with_mut(|l| l.timestamp = now + 60);
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn chaos_test_multigrant_lifecycle(
        initial_terms in 1u32..4,
        actions in proptest::collection::vec(action_strategy(), 1..35),
    ) {
        let mut w = chaos_world(initial_terms);
        w.assert_conservation();
        w.assert_escrow_matches_liability();

        for action in &actions {
            w.apply(action);
            w.assert_conservation();
            w.assert_escrow_matches_liability();
            w.assert_terms_consistent();
        }
    }
}
