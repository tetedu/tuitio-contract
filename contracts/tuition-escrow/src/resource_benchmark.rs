//! Resource measurements for the escrow's largest supported workloads.
//!
//! These run as ordinary `cargo test` cases so CI exercises them. They use the
//! SDK's invocation metering (`Env::cost_estimate`) rather than wall-clock time,
//! because ledger cost is charged in modelled CPU instructions, memory and
//! ledger-entry I/O, not elapsed time.
//!
//! Mainnet limits are the snapshot baked into `soroban-sdk` 27.0.6's
//! `InvocationResourceLimits::mainnet()` (taken 2026-07-10) and enforce
//! themselves by default on every invocation. The assertions below repeat those
//! numbers explicitly so a failure names the dimension that regressed.

extern crate std;

use crate::*;
use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
use soroban_sdk::{
    testutils::{Address as _, Ledger as _},
    token, vec, Address, Env, String,
};

/// Dispute window used by the fixture, in seconds.
const WINDOW: u64 = 7 * 24 * 60 * 60;
/// Per-term amount in the fixture, 10 USDC at 7 decimals.
const TERM_AMOUNT: i128 = 10_0000000;
/// Terms per grant in the sweep fixture.
const SWEEP_TERMS: u32 = 2;

/// Largest `terms_total` a grant can have, and so the longest timeline
/// `get_terms` is ever asked to return.
///
/// The ledger's 400-entry transaction footprint once set this ceiling, back
/// when term state cost one entry per term and the contract placed no cap of
/// its own. Both have changed: `terms_total` is capped at [`MAX_TERMS`], and
/// term state is packed into a status bitmap plus one metadata vector, so a
/// timeline costs a constant footprint however long it is. Measuring at the
/// contract's own cap is therefore the honest worst case.
const MAX_READABLE_TERMS: u32 = MAX_TERMS;

// `InvocationResourceLimits::mainnet()`, soroban-sdk 27.0.6 (2026-07-10).
const MAINNET_INSTRUCTIONS: i64 = 400_000_000;
const MAINNET_MEM_BYTES: i64 = 41_943_040;
const MAINNET_DISK_READ_ENTRIES: u32 = 200;
const MAINNET_WRITE_ENTRIES: u32 = 200;
const MAINNET_LEDGER_ENTRIES: u32 = 400;
const MAINNET_DISK_READ_BYTES: u32 = 200_000;
const MAINNET_WRITE_BYTES: u32 = 132_096;
const MAINNET_EVENT_BYTES: u32 = 16_384;

/// Resources metered for one top-level contract invocation.
struct Usage {
    instructions: i64,
    mem_bytes: i64,
    mem_read_entries: u32,
    disk_read_entries: u32,
    write_entries: u32,
    disk_read_bytes: u32,
    write_bytes: u32,
    contract_events_size_bytes: u32,
}

impl Usage {
    fn capture(env: &Env) -> Self {
        let r = env.cost_estimate().resources();
        Self {
            instructions: r.instructions,
            mem_bytes: r.mem_bytes,
            mem_read_entries: r.memory_read_entries,
            disk_read_entries: r.disk_read_entries,
            write_entries: r.write_entries,
            disk_read_bytes: r.disk_read_bytes,
            write_bytes: r.write_bytes,
            contract_events_size_bytes: r.contract_events_size_bytes,
        }
    }

    fn ledger_entries(&self) -> u32 {
        self.mem_read_entries + self.disk_read_entries + self.write_entries
    }
}

fn percent(used: i64, limit: i64) -> f64 {
    used as f64 * 100.0 / limit as f64
}

/// Prints the measurement and fails if any dimension exceeds the mainnet budget.
fn assert_within_mainnet(operation: &str, usage: &Usage) {
    std::println!(
        "{operation}: instructions={}/{} ({:.2}%), mem_bytes={}/{} ({:.2}%), \
         ledger_entries={}/{} ({} read + {} disk + {} write), \
         disk_read_bytes={}/{}, write_bytes={}/{}, event_bytes={}/{}",
        usage.instructions,
        MAINNET_INSTRUCTIONS,
        percent(usage.instructions, MAINNET_INSTRUCTIONS),
        usage.mem_bytes,
        MAINNET_MEM_BYTES,
        percent(usage.mem_bytes, MAINNET_MEM_BYTES),
        usage.ledger_entries(),
        MAINNET_LEDGER_ENTRIES,
        usage.mem_read_entries,
        usage.disk_read_entries,
        usage.write_entries,
        usage.disk_read_bytes,
        MAINNET_DISK_READ_BYTES,
        usage.write_bytes,
        MAINNET_WRITE_BYTES,
        usage.contract_events_size_bytes,
        MAINNET_EVENT_BYTES,
    );

    assert!(
        usage.instructions <= MAINNET_INSTRUCTIONS,
        "{operation} needs {} instructions, over the mainnet limit of {MAINNET_INSTRUCTIONS}",
        usage.instructions
    );
    assert!(
        usage.mem_bytes <= MAINNET_MEM_BYTES,
        "{operation} needs {} memory bytes, over the mainnet limit of {MAINNET_MEM_BYTES}",
        usage.mem_bytes
    );
    assert!(
        usage.disk_read_entries <= MAINNET_DISK_READ_ENTRIES,
        "{operation} reads {} disk entries, over the mainnet limit of {MAINNET_DISK_READ_ENTRIES}",
        usage.disk_read_entries
    );
    assert!(
        usage.write_entries <= MAINNET_WRITE_ENTRIES,
        "{operation} writes {} entries, over the mainnet limit of {MAINNET_WRITE_ENTRIES}",
        usage.write_entries
    );
    assert!(
        usage.ledger_entries() <= MAINNET_LEDGER_ENTRIES,
        "{operation} touches {} ledger entries, over the mainnet footprint of {MAINNET_LEDGER_ENTRIES}",
        usage.ledger_entries()
    );
    assert!(
        usage.disk_read_bytes <= MAINNET_DISK_READ_BYTES,
        "{operation} reads {} disk bytes, over the mainnet limit of {MAINNET_DISK_READ_BYTES}",
        usage.disk_read_bytes
    );
    assert!(
        usage.write_bytes <= MAINNET_WRITE_BYTES,
        "{operation} writes {} bytes, over the mainnet limit of {MAINNET_WRITE_BYTES}",
        usage.write_bytes
    );
    assert!(
        usage.contract_events_size_bytes <= MAINNET_EVENT_BYTES,
        "{operation} emits {} event bytes, over the mainnet limit of {MAINNET_EVENT_BYTES}",
        usage.contract_events_size_bytes
    );
}

struct Fixture {
    env: Env,
    escrow: TuitionEscrowClient<'static>,
    token: token::TokenClient<'static>,
    sponsor: Address,
    beneficiary: Address,
    institution: Address,
    payout: Address,
}

fn setup() -> Fixture {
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

    let escrow_id = env.register(TuitionEscrow, ());
    let escrow = TuitionEscrowClient::new(&env, &escrow_id);
    escrow.initialize(&escrow_admin, &registry_id, &WINDOW);
    registry.set_escrow(&escrow_id);

    let sac = env.register_stellar_asset_contract_v2(token_admin);
    let token_id = sac.address();
    token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &(i128::MAX / 2));
    escrow.allow_token(&token_id);

    registry.register(
        &institution,
        &payout,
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
        payout,
    }
}

impl Fixture {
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
}

/// get_terms at the largest grant a single mainnet transaction can read.
#[test]
fn get_terms_at_maximum_grant_size_stays_within_mainnet_limits() {
    let f = setup();
    let grant_id = f.create(MAX_READABLE_TERMS);

    // Fixture setup consumes the test environment's root CPU budget; reset it
    // so the measurement covers only the call under test. Invocation resource
    // limits stay enforced.
    f.env.cost_estimate().budget().reset_unlimited();
    let terms = f.escrow.get_terms(&grant_id);
    let usage = Usage::capture(&f.env);

    assert_eq!(terms.len(), MAX_READABLE_TERMS);
    assert!(terms.iter().all(|term| term.status == TermStatus::Pending));
    assert_within_mainnet("get_terms", &usage);

    // Packed term state means the footprint does not grow with the timeline:
    // reading the longest grant the contract will create must touch no more
    // entries than reading the shortest one. That is the guarantee worth
    // pinning here; the absolute number depends on how many indexes the
    // contract happens to keep.
    let single = setup();
    let short_grant = single.create(1);
    single.env.cost_estimate().budget().reset_unlimited();
    let _ = single.escrow.get_terms(&short_grant);
    let short_usage = Usage::capture(&single.env);
    assert_eq!(
        usage.ledger_entries(),
        short_usage.ledger_entries(),
        "a {MAX_READABLE_TERMS}-term timeline must cost the same footprint as a one-term timeline"
    );
}

/// sweep with a full MAX_SWEEP batch, every entry due.
#[test]
fn sweep_at_max_batch_size_stays_within_mainnet_limits() {
    let f = setup();
    // A full batch is more grants than the default rate limit allows one
    // sponsor per window; the batch's resource cost is what this measures.
    f.escrow.set_grant_rate_limit(&(MAX_SWEEP + 1), &17_280);
    let mut grant_ids = vec![&f.env];
    for _ in 0..MAX_SWEEP {
        let grant_id = f.create(SWEEP_TERMS);
        f.escrow.attest_term(&grant_id, &0, &None);
        grant_ids.push_back(grant_id);
    }
    let now = f.env.ledger().timestamp();
    f.env.ledger().with_mut(|l| l.timestamp = now + WINDOW + 1);

    f.env.cost_estimate().budget().reset_unlimited();
    let released = f.escrow.sweep(&grant_ids);
    let usage = Usage::capture(&f.env);

    assert_eq!(released, MAX_SWEEP);
    assert_eq!(
        f.token.balance(&f.payout),
        TERM_AMOUNT * i128::from(MAX_SWEEP)
    );
    assert_within_mainnet("sweep", &usage);
}
