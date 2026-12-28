//! Resource benchmarks at the largest supported shapes for `get_terms` and
//! `sweep`.
//!
//! The escrow does not currently cap `terms_total`, so this test uses 100
//! terms as the high-end grant size. `sweep` is measured at the batch limit the
//! contract itself reports, so a change to that limit keeps this benchmark
//! honest instead of silently measuring a smaller batch. Both calls must fit
//! within Stellar mainnet's per-invocation resource limits.

use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
use soroban_sdk::{
    testutils::{Address as _, EnvTestConfig, Ledger as _},
    token, Address, Env, String, Vec,
};
use tuition_escrow::{GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};

const TERM_AMOUNT: i128 = 50_0000000;
const WINDOW: u64 = 7 * 24 * 60 * 60;
/// High-end grant size used for the `get_terms` benchmark.
const MAX_TERMS: u32 = 100;
const GRANT_TERMS: u32 = 2;
const TOTAL_FUNDING: i128 = 1_000_000_000_000;

// Stellar mainnet per-invocation limits.
const MAINNET_CPU_LIMIT: u64 = 400_000_000;
const MAINNET_MEMORY_LIMIT: u64 = 41_943_040;

// Regression ceilings roughly twice the observed cost, so an unexpected
// increase in work fails CI while normal compiler noise does not.
const GET_TERMS_CPU_CEILING: u64 = 10_000_000;
const GET_TERMS_MEMORY_CEILING: u64 = 2_500_000;
const SWEEP_CPU_CEILING: u64 = 26_000_000;
// The escrow analytics aggregate adds one persistent read and write per
// batch; the ceiling keeps the original headroom over the observed cost.
const SWEEP_MEMORY_CEILING: u64 = 5_100_000;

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
    let env = Env::new_with_config(EnvTestConfig {
        capture_snapshot_at_drop: false,
    });
    env.mock_all_auths();
    // The default host budget is lower than the mainnet limit asserted below.
    env.cost_estimate().budget().reset_unlimited();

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
    registry.register(
        &institution,
        &school_payout,
        &String::from_str(&env, "Benchmark College"),
        &String::from_str(&env, "RW"),
    );
    registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
    registry.begin_verification(&institution);
    registry.verify(&institution);

    let escrow_id = env.register(TuitionEscrow, ());
    let escrow = TuitionEscrowClient::new(&env, &escrow_id);
    escrow.initialize(&escrow_admin, &registry_id, &WINDOW);
    // Reputation reports are only accepted from an escrow the registry knows.
    registry.set_escrow(&escrow_id);

    let sac = env.register_stellar_asset_contract_v2(token_admin);
    let token_id = sac.address();
    token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &TOTAL_FUNDING);
    escrow.allow_token(&token_id);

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

fn invocation_budget(env: &Env) -> (u64, u64) {
    let budget = env.cost_estimate().budget();
    (budget.cpu_instruction_cost(), budget.memory_bytes_cost())
}

fn assert_within_mainnet_limits(label: &str, cpu: u64, memory: u64) {
    assert!(cpu > 0, "{label} reported zero CPU instructions");
    assert!(memory > 0, "{label} reported zero memory bytes");
    assert!(
        cpu <= MAINNET_CPU_LIMIT,
        "{label} used {cpu} CPU instructions, above mainnet limit {MAINNET_CPU_LIMIT}"
    );
    assert!(
        memory <= MAINNET_MEMORY_LIMIT,
        "{label} used {memory} memory bytes, above mainnet limit {MAINNET_MEMORY_LIMIT}"
    );
}

#[test]
fn get_terms_at_high_end_grant_size_stays_within_mainnet_resource_limits() {
    let f = setup();
    let grant_id = f.escrow.create_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &f.token.address,
        &TERM_AMOUNT,
        &MAX_TERMS,
        &None,
    );

    f.escrow.attest_term(&grant_id, &0, &None);
    let terms = f.escrow.get_terms(&grant_id);
    let (cpu, memory) = invocation_budget(&f.env);
    assert_within_mainnet_limits("get_terms(100)", cpu, memory);
    assert!(
        cpu <= GET_TERMS_CPU_CEILING,
        "get_terms(100) CPU {cpu} exceeded regression ceiling {GET_TERMS_CPU_CEILING}"
    );
    assert!(
        memory <= GET_TERMS_MEMORY_CEILING,
        "get_terms(100) memory {memory} exceeded regression ceiling {GET_TERMS_MEMORY_CEILING}"
    );

    assert_eq!(terms.len(), MAX_TERMS);
    for (index, term) in terms.iter().enumerate() {
        if index == 0 {
            assert_eq!(term.status, TermStatus::Attested);
            assert_eq!(term.release_after, term.attested_at + WINDOW);
        } else {
            assert_eq!(term.status, TermStatus::Pending);
            assert_eq!(term.attested_at, 0);
            assert_eq!(term.release_after, 0);
        }
    }

    println!("benchmark get_terms({MAX_TERMS}): CPU {cpu} / mem {memory}");
}

#[test]
fn sweep_at_max_batch_stays_within_mainnet_resource_limits() {
    let f = setup();
    let max_batch = f.escrow.get_max_batch_size() as usize;
    // A full batch is more grants than the default rate limit allows one
    // sponsor per window; the batch's resource cost is what this measures.
    f.escrow
        .set_grant_rate_limit(&(max_batch as u32 + 1), &17_280);
    let mut grant_ids: std::vec::Vec<u64> = std::vec::Vec::with_capacity(max_batch);

    for expected_id in 0..max_batch as u64 {
        let grant_id = f.escrow.create_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &TERM_AMOUNT,
            &GRANT_TERMS,
            &None,
        );
        assert_eq!(grant_id, expected_id);
        f.escrow.attest_term(&grant_id, &0, &None);
        grant_ids.push(grant_id);
    }

    let now = f.env.ledger().timestamp();
    f.env
        .ledger()
        .with_mut(|ledger| ledger.timestamp = now + WINDOW + 1);

    let mut batch = Vec::new(&f.env);
    for &grant_id in &grant_ids {
        batch.push_back(grant_id);
    }
    let released = f.escrow.sweep(&batch);
    let (cpu, memory) = invocation_budget(&f.env);
    assert_within_mainnet_limits("sweep(max_batch)", cpu, memory);
    assert!(
        cpu <= SWEEP_CPU_CEILING,
        "sweep(max_batch) CPU {cpu} exceeded regression ceiling {SWEEP_CPU_CEILING}"
    );
    assert!(
        memory <= SWEEP_MEMORY_CEILING,
        "sweep(max_batch) memory {memory} exceeded regression ceiling {SWEEP_MEMORY_CEILING}"
    );

    assert_eq!(released, max_batch as u32);
    assert_eq!(
        f.token.balance(&f.school_payout),
        TERM_AMOUNT * max_batch as i128
    );
    assert_eq!(
        f.token.balance(&f.escrow.address),
        TERM_AMOUNT * max_batch as i128
    );
    for &grant_id in &grant_ids {
        let grant = f.escrow.get_grant(&grant_id);
        assert_eq!(grant.status, GrantStatus::Active);
        assert_eq!(grant.next_term, 1);
        assert_eq!(f.escrow.locked_amount(&grant_id), TERM_AMOUNT);
    }

    println!("benchmark sweep({max_batch}): CPU {cpu} / mem {memory}");
}
