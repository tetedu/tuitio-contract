#![allow(dead_code)]

use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
use soroban_sdk::{
    testutils::{Address as _, EnvTestConfig, Ledger as _},
    token, vec, Address, Env, String, Vec,
};
use tuition_escrow::{
    DisputeTierConfig, EscrowError, Operation, TuitionEscrow, TuitionEscrowClient,
};

pub const TERM_AMOUNT: i128 = 50_0000000;
pub const TERMS: u32 = 4;
pub const WINDOW: u64 = 7 * 24 * 60 * 60;
pub const FUNDING: i128 = 10_000_000_000;
pub const TIER1: u64 = 1_000;
pub const TIER2: u64 = 2_000;
pub const TIER3: u64 = 3_000;

pub struct Fixture<'a> {
    pub env: Env,
    pub escrow: TuitionEscrowClient<'a>,
    pub registry: InstitutionRegistryClient<'a>,
    pub token: token::TokenClient<'a>,
    pub sponsor: Address,
    pub beneficiary: Address,
    pub institution: Address,
    pub school_payout: Address,
    pub signers: Vec<Address>,
    pub mediator: Address,
}

pub fn setup() -> Fixture<'static> {
    let env = Env::new_with_config(EnvTestConfig {
        capture_snapshot_at_drop: false,
    });
    env.mock_all_auths();
    let signers = vec![&env, Address::generate(&env)];
    build(env, signers, 1)
}

pub fn setup_multisig(threshold: u32) -> Fixture<'static> {
    let env = Env::new_with_config(EnvTestConfig {
        capture_snapshot_at_drop: false,
    });
    env.mock_all_auths();
    let signers = vec![
        &env,
        Address::generate(&env),
        Address::generate(&env),
        Address::generate(&env),
    ];
    build(env, signers, threshold)
}

fn build(env: Env, signers: Vec<Address>, threshold: u32) -> Fixture<'static> {
    let registry_admin = Address::generate(&env);
    let sponsor = Address::generate(&env);
    let beneficiary = Address::generate(&env);
    let institution = Address::generate(&env);
    let school_payout = Address::generate(&env);
    let mediator = Address::generate(&env);
    let token_admin = Address::generate(&env);

    let registry_id = env.register(InstitutionRegistry, ());
    let registry = InstitutionRegistryClient::new(&env, &registry_id);
    registry.initialize(&registry_admin);

    let escrow_id = env.register(TuitionEscrow, ());
    let escrow = TuitionEscrowClient::new(&env, &escrow_id);
    escrow.initialize_multisig(&registry_id, &WINDOW, &signers, &threshold);
    // The registry only accepts reputation updates from the escrow it was
    // told about, and the escrow only funds grants in a token the admin
    // allowed. A fixture that skips either one fails at the first attestation
    // or the first grant.
    registry.set_escrow(&escrow_id);

    let sac = env.register_stellar_asset_contract_v2(token_admin);
    let token_id = sac.address();
    token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &FUNDING);
    escrow.allow_token(&token_id);

    registry.register(
        &institution,
        &school_payout,
        &String::from_str(&env, "Tier Test College"),
        &String::from_str(&env, "RW"),
    );
    // Verification is the last step of a staged onboarding, not a single call.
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
        signers,
        mediator,
    }
}

impl Fixture<'_> {
    pub fn create(&self) -> u64 {
        self.create_with(TERM_AMOUNT, TERMS)
    }

    pub fn create_with(&self, term_amount: i128, terms_total: u32) -> u64 {
        self.escrow.create_grant(
            &self.sponsor,
            &self.beneficiary,
            &self.institution,
            &self.token.address,
            &term_amount,
            &terms_total,
            &None,
        )
    }

    pub fn advance(&self, seconds: u64) {
        let now = self.env.ledger().timestamp();
        self.env.ledger().with_mut(|l| l.timestamp = now + seconds);
    }

    pub fn attest_and_wait(&self, grant_id: u64, term: u32) {
        self.escrow.attest_term(&grant_id, &term, &None);
        self.advance(WINDOW + 1);
    }

    pub fn dispute(&self, grant_id: u64, term: u32) {
        self.escrow.attest_term(&grant_id, &term, &None);
        self.escrow.dispute_term(&grant_id, &term);
    }

    pub fn tier_config(
        &self,
        mediator: Option<Address>,
        tier1_outcome_release: bool,
        tier1_max_auto_amount: i128,
    ) -> DisputeTierConfig {
        DisputeTierConfig {
            tier1_timeout: TIER1,
            tier2_timeout: TIER2,
            tier3_timeout: TIER3,
            tier1_outcome_release,
            tier1_max_auto_amount,
            mediator,
        }
    }

    /// Proposes, approves up to the threshold, and returns the proposal id.
    pub fn approve_all(&self, proposal_id: u64, proposer_index: usize) {
        let threshold = self.escrow.threshold();
        let mut approvals = 1u32;
        let mut i = 0usize;
        while approvals < threshold && i < self.signers.len() as usize {
            if i != proposer_index {
                let signer = self.signers.get(i as u32).unwrap();
                self.escrow.approve_operation(&signer, &proposal_id);
                approvals += 1;
            }
            i += 1;
        }
    }

    pub fn propose_and_execute(&self, operation: Operation) -> u64 {
        let proposer = self.signers.get(0).unwrap();
        let id = self.escrow.propose_operation(&proposer, &operation);
        self.approve_all(id, 0);
        self.escrow.execute_operation(&proposer, &id);
        id
    }

    pub fn configure_tiers(
        &self,
        mediator: Option<Address>,
        tier1_outcome_release: bool,
        tier1_max_auto_amount: i128,
    ) {
        let config = self.tier_config(mediator, tier1_outcome_release, tier1_max_auto_amount);
        self.propose_and_execute(Operation::SetDisputeTiers(config));
    }

    pub fn set_mediator(&self, mediator: Option<Address>) {
        self.propose_and_execute(Operation::SetMediator(mediator));
    }
}

pub fn typed_err<T, E>(
    result: Result<Result<T, E>, Result<EscrowError, soroban_sdk::InvokeError>>,
) -> EscrowError {
    result
        .err()
        .expect("call should fail")
        .expect("typed error")
}
