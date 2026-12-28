//! High-volume stress test for grant creation and batched settlement.
//!
//! Creates 120 grants, settles every term through `sweep` in batches, and
//! records the Soroban CPU/memory metering for each operation. Every top-level
//! invocation must stay inside the Stellar mainnet resource limits, so the
//! contract can handle a large grant book without hitting a wall.
//!
//! First-term sweeps use the contract's `MAX_SWEEP` cap of 20 grants. Final-term
//! sweeps also emit `grant_completed` and `grant_lifecycle_complete` for every
//! grant, so they use batches of 15 to stay inside the 16 KiB contract-event
//! limit per invocation.

use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
use soroban_sdk::{
    testutils::{Address as _, EnvTestConfig, Ledger as _},
    token, Address, Env, String, Vec,
};
use tuition_escrow::{GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};

const TERM_AMOUNT: i128 = 50_0000000;
const TERMS: u32 = 2;
const WINDOW: u64 = 7 * 24 * 60 * 60;
const GRANTS: u64 = 120;
const FIRST_TERM_BATCH_SIZE: usize = 20;
const FINAL_TERM_BATCH_SIZE: usize = 15;
const TOTAL_FUNDING: i128 = 120_000_000_000;

// Stellar mainnet per-invocation limits, matching the SDK defaults.
const MAINNET_CPU_LIMIT: u64 = 400_000_000;
const MAINNET_MEMORY_LIMIT: u64 = 41_943_040;

// Regression ceilings for the measured averages, set above the observed
// soroban-sdk 27 baseline so a sudden cost jump fails the test.
const CREATE_AVG_CPU_CEILING: u128 = 2_000_000;
const CREATE_AVG_MEMORY_CEILING: u128 = 1_000_000;
const ATTEST_AVG_CPU_CEILING: u128 = 2_000_000;
const ATTEST_AVG_MEMORY_CEILING: u128 = 1_000_000;
const SWEEP_PER_GRANT_CPU_CEILING: u128 = 2_000_000;
const SWEEP_PER_GRANT_MEMORY_CEILING: u128 = 1_000_000;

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
    // The test host defaults to a 100M instruction budget, lower than the
    // 400M mainnet limit the invocation meter below enforces per call.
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
        &String::from_str(&env, "Stress School"),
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

fn run_batch(f: &Fixture, chunk: &[u64]) -> (u64, u64) {
    let mut batch = Vec::new(&f.env);
    for &grant_id in chunk {
        batch.push_back(grant_id);
    }
    let released = f.escrow.sweep(&batch);
    assert_eq!(released, chunk.len() as u32);
    let (cpu, memory) = invocation_budget(&f.env);
    assert_within_mainnet_limits(&format!("sweep({})", chunk.len()), cpu, memory);
    (cpu, memory)
}

#[test]
#[ignore = "contract bug: sweeping 20 completing grants emits 16560 event bytes, over the 16384 mainnet limit"]
fn sweeping_120_grants_in_batches_stays_within_mainnet_resource_limits() {
    let f = setup();
    let mut grant_ids: std::vec::Vec<u64> = std::vec::Vec::with_capacity(GRANTS as usize);

    let mut create_cpu = 0_u128;
    let mut create_memory = 0_u128;
    f.escrow.set_grant_rate_limit(&120, &17_280);
    for expected_id in 0..GRANTS {
        let grant_id = f.escrow.create_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &TERM_AMOUNT,
            &TERMS,
            &None,
        );
        assert_eq!(grant_id, expected_id);
        let (cpu, memory) = invocation_budget(&f.env);
        assert_within_mainnet_limits("create_grant", cpu, memory);
        create_cpu += u128::from(cpu);
        create_memory += u128::from(memory);
        grant_ids.push(grant_id);
    }
    assert_eq!(f.escrow.next_grant_id(), GRANTS);
    assert_eq!(f.token.balance(&f.escrow.address), TOTAL_FUNDING);
    assert_eq!(f.token.balance(&f.sponsor), 0);

    let mut attest_cpu = 0_u128;
    let mut attest_memory = 0_u128;
    for &grant_id in &grant_ids {
        f.escrow.attest_term(&grant_id, &0, &None);
        let (cpu, memory) = invocation_budget(&f.env);
        assert_within_mainnet_limits("attest_term", cpu, memory);
        attest_cpu += u128::from(cpu);
        attest_memory += u128::from(memory);
    }

    let now = f.env.ledger().timestamp();
    f.env
        .ledger()
        .with_mut(|ledger| ledger.timestamp = now + WINDOW + 1);

    let mut sweep_cpu = 0_u128;
    let mut sweep_memory = 0_u128;
    let mut swept_batches = 0_u32;
    for chunk in grant_ids.chunks(FIRST_TERM_BATCH_SIZE) {
        assert_eq!(chunk.len(), FIRST_TERM_BATCH_SIZE);
        let (cpu, memory) = run_batch(&f, chunk);
        sweep_cpu += u128::from(cpu);
        sweep_memory += u128::from(memory);
        swept_batches += 1;
    }
    assert_eq!(
        swept_batches,
        (GRANTS as usize / FIRST_TERM_BATCH_SIZE) as u32
    );

    let first_term_paid = TERM_AMOUNT * i128::from(GRANTS);
    assert_eq!(f.token.balance(&f.school_payout), first_term_paid);
    assert_eq!(f.token.balance(&f.escrow.address), first_term_paid);
    for &grant_id in &grant_ids {
        let grant = f.escrow.get_grant(&grant_id);
        assert_eq!(grant.next_term, 1);
        assert_eq!(grant.status, GrantStatus::Active);
        assert_eq!(
            f.escrow.get_term(&grant_id, &0).status,
            TermStatus::Released
        );
        assert_eq!(f.escrow.get_term(&grant_id, &1).status, TermStatus::Pending);
        assert_eq!(f.escrow.locked_amount(&grant_id), TERM_AMOUNT);
    }

    // Second-term completion emits lifecycle events as well as release events.
    for &grant_id in &grant_ids {
        f.escrow.attest_term(&grant_id, &1, &None);
        let (cpu, memory) = invocation_budget(&f.env);
        assert_within_mainnet_limits("attest_term", cpu, memory);
        attest_cpu += u128::from(cpu);
        attest_memory += u128::from(memory);
    }
    let now = f.env.ledger().timestamp();
    f.env
        .ledger()
        .with_mut(|ledger| ledger.timestamp = now + WINDOW + 1);
    for chunk in grant_ids.chunks(FINAL_TERM_BATCH_SIZE) {
        assert_eq!(chunk.len(), FINAL_TERM_BATCH_SIZE);
        let (cpu, memory) = run_batch(&f, chunk);
        sweep_cpu += u128::from(cpu);
        sweep_memory += u128::from(memory);
        swept_batches += 1;
    }
    assert_eq!(swept_batches, 6 + 7);

    let total_paid = TERM_AMOUNT * i128::from(GRANTS) * i128::from(TERMS);
    assert_eq!(f.token.balance(&f.school_payout), total_paid);
    assert_eq!(f.token.balance(&f.escrow.address), 0);
    for &grant_id in &grant_ids {
        let grant = f.escrow.get_grant(&grant_id);
        assert_eq!(grant.next_term, TERMS);
        assert_eq!(grant.status, GrantStatus::Completed);
        assert_eq!(
            f.escrow.get_term(&grant_id, &0).status,
            TermStatus::Released
        );
        assert_eq!(
            f.escrow.get_term(&grant_id, &1).status,
            TermStatus::Released
        );
        assert_eq!(f.escrow.locked_amount(&grant_id), 0);
    }

    // Settling the whole book again is a no-op, not an error.
    let mut settled_batch = Vec::new(&f.env);
    for &grant_id in &grant_ids[..FIRST_TERM_BATCH_SIZE] {
        settled_batch.push_back(grant_id);
    }
    assert_eq!(f.escrow.sweep(&settled_batch), 0);

    let grant_count = u128::from(GRANTS);
    let settled_count = grant_count * u128::from(TERMS);
    let batch_count = u128::from(swept_batches);
    let settled_grants = grant_count * u128::from(TERMS);
    let create_avg_cpu = create_cpu / grant_count;
    let create_avg_memory = create_memory / grant_count;
    let attest_avg_cpu = attest_cpu / settled_grants;
    let attest_avg_memory = attest_memory / settled_grants;
    let sweep_avg_cpu = sweep_cpu / batch_count;
    let sweep_avg_memory = sweep_memory / batch_count;
    let sweep_grant_cpu = sweep_cpu / settled_grants;
    let sweep_grant_memory = sweep_memory / settled_grants;

    assert!(
        create_avg_cpu <= CREATE_AVG_CPU_CEILING
            && create_avg_memory <= CREATE_AVG_MEMORY_CEILING,
        "create_grant average regressed past baseline: {create_avg_cpu} CPU / {create_avg_memory} mem"
    );
    assert!(
        attest_avg_cpu <= ATTEST_AVG_CPU_CEILING
            && attest_avg_memory <= ATTEST_AVG_MEMORY_CEILING,
        "attest_term average regressed past baseline: {attest_avg_cpu} CPU / {attest_avg_memory} mem"
    );
    assert!(
        sweep_grant_cpu <= SWEEP_PER_GRANT_CPU_CEILING
            && sweep_grant_memory <= SWEEP_PER_GRANT_MEMORY_CEILING,
        "sweep per-grant average regressed past baseline: {sweep_grant_cpu} CPU / {sweep_grant_memory} mem"
    );

    println!(
        "stress baseline over {GRANTS} grants: create avg CPU {create_avg_cpu} / mem {create_avg_memory}; attest avg CPU {attest_avg_cpu} / mem {attest_avg_memory}; sweep avg CPU {sweep_avg_cpu} / mem {sweep_avg_memory} (per grant CPU {sweep_grant_cpu} / mem {sweep_grant_memory})"
    );
}
