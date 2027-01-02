//! Upgrade path preservation test (#96).
//!
//! Deploys v1 from the compiled escrow wasm, builds a distinct v2 wasm by
//! appending a custom section (same behaviour, different code hash), creates
//! active grants in each lifecycle state, applies the timelocked upgrade, and
//! verifies that every piece of existing state is still readable and usable.

use std::fs;
use std::path::PathBuf;

use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
use soroban_sdk::{
    testutils::{Address as _, EnvTestConfig, Ledger as _},
    token, Address, BytesN, Env, String,
};
use tuition_escrow::{
    Config, EscrowError, Grant, GrantSettings, GrantStatus, Term, TermCounts, TermStatus,
    TuitionEscrowClient, UPGRADE_TIMELOCK_SECS,
};

const TERM_AMOUNT: i128 = 50_0000000;
const WINDOW: u64 = 7 * 24 * 60 * 60;
const DAY: u64 = 24 * 60 * 60;
const FUNDING: i128 = 10_000_000_000_000;

fn wasm_path() -> PathBuf {
    if let Ok(path) = std::env::var("TUITION_ESCROW_WASM") {
        return PathBuf::from(path);
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .expect("contract crate lives under contracts/")
        .parent()
        .expect("workspace root is two levels above the crate");
    // Prefer the optimized artifact from `stellar contract build --out-dir out`:
    // the plain cargo wasm can exceed the 128 KiB network code limit and the
    // host rejects uploading it.
    let optimized = workspace_root.join("out/tuition_escrow.wasm");
    if optimized.exists() {
        return optimized;
    }
    workspace_root.join("target/wasm32v1-none/release/tuition_escrow.wasm")
}

fn write_uleb128(out: &mut Vec<u8>, mut value: u32) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

/// Produces a valid wasm module with a different hash by appending a custom
/// section. Custom sections are ignored by the runtime, so v2 keeps the same
/// entrypoints while genuinely replacing the contract executable.
fn with_custom_section(wasm: &[u8], name: &[u8], data: &[u8]) -> Vec<u8> {
    let mut payload = Vec::new();
    write_uleb128(&mut payload, name.len() as u32);
    payload.extend_from_slice(name);
    payload.extend_from_slice(data);

    let mut out = wasm.to_vec();
    out.push(0);
    write_uleb128(&mut out, payload.len() as u32);
    out.extend_from_slice(&payload);
    out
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

fn setup(wasm: &[u8]) -> Fixture {
    let env = Env::new_with_config(EnvTestConfig {
        capture_snapshot_at_drop: false,
    });
    env.mock_all_auths();
    env.ledger().with_mut(|l| l.timestamp = 1_700_000_000);

    let registry_admin = Address::generate(&env);
    let admin = Address::generate(&env);
    let sponsor = Address::generate(&env);
    let beneficiary = Address::generate(&env);
    let institution = Address::generate(&env);
    let payout = Address::generate(&env);
    let token_admin = Address::generate(&env);

    let registry_id = env.register(InstitutionRegistry, ());
    let registry = InstitutionRegistryClient::new(&env, &registry_id);
    registry.initialize(&registry_admin);

    let escrow_id = env.register(wasm, ());
    let escrow = TuitionEscrowClient::new(&env, &escrow_id);
    escrow.initialize(&admin, &registry_id, &WINDOW);
    registry.set_escrow(&escrow_id);

    let sac = env.register_stellar_asset_contract_v2(token_admin);
    let token_id = sac.address();
    token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &FUNDING);
    escrow.allow_token(&token_id);

    registry.register(
        &institution,
        &payout,
        &String::from_str(&env, "Upgrade Test College"),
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

fn escrow_err<T, E>(
    result: Result<Result<T, E>, Result<EscrowError, soroban_sdk::InvokeError>>,
) -> EscrowError {
    result
        .err()
        .expect("call should fail")
        .expect("typed escrow error")
}

fn assert_grant_unchanged(before: &Grant, after: &Grant) {
    assert_eq!(after.sponsor, before.sponsor);
    assert_eq!(after.beneficiary, before.beneficiary);
    assert_eq!(after.institution, before.institution);
    assert_eq!(after.token, before.token);
    assert_eq!(after.term_amount, before.term_amount);
    assert_eq!(after.terms_total, before.terms_total);
    assert_eq!(after.next_term, before.next_term);
    assert_eq!(after.status, before.status);
    assert_eq!(after.created_at, before.created_at);
    assert_eq!(after.total_released, before.total_released);
    assert_eq!(after.total_refunded, before.total_refunded);
    assert_eq!(after.total_disputed, before.total_disputed);
    assert_eq!(after.dispute_window, before.dispute_window);
    assert_eq!(after.depends_on, before.depends_on);
}

fn assert_term_unchanged(before: &Term, after: &Term) {
    assert_eq!(after.status, before.status);
    assert_eq!(after.attested_at, before.attested_at);
    assert_eq!(after.release_after, before.release_after);
    assert_eq!(after.evidence_hash, before.evidence_hash);
}

fn assert_config_unchanged(before: &Config, after: &Config) {
    assert_eq!(after.admin, before.admin);
    assert_eq!(after.registry, before.registry);
    assert_eq!(after.dispute_window, before.dispute_window);
    assert_eq!(after.max_batch_size, before.max_batch_size);
}

#[test]
fn upgrade_preserves_active_grants_and_storage_layout() {
    let v1 = fs::read(wasm_path()).unwrap_or_else(|err| {
        panic!(
            "could not read escrow wasm at {}: {err}\nBuild it first with `stellar contract build` \
             or `cargo build --release --target wasm32v1-none -p tuition-escrow`.",
            wasm_path().display()
        )
    });
    let v2 = with_custom_section(&v1, b"tuitio-upgrade-test", b"contract-v2");

    let f = setup(&v1);
    let v2_hash: BytesN<32> = f.env.deployer().upload_contract_wasm(v2.as_slice());

    // Build active state in several lifecycle stages before the upgrade.
    let grant_active = f.escrow.create_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &f.token.address,
        &TERM_AMOUNT,
        &4,
        &None,
    );
    let grant_disputed = f.escrow.create_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &f.token.address,
        &TERM_AMOUNT,
        &3,
        &None,
    );
    let now = f.env.ledger().timestamp();
    let schedule = soroban_sdk::vec![&f.env, now + 10 * DAY, now + 20 * DAY];
    let grant_scheduled = f.escrow.create_scheduled_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &f.token.address,
        &TERM_AMOUNT,
        &schedule,
    );
    let grant_pending = f.escrow.create_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &f.token.address,
        &TERM_AMOUNT,
        &2,
        &None,
    );
    let template_id = f.escrow.create_template(&f.sponsor, &TERM_AMOUNT, &2);

    let attester = Address::generate(&f.env);
    f.escrow.set_attester(&f.institution, &attester);

    f.escrow.attest_term(&grant_active, &0, &None);
    let evidence = String::from_str(&f.env, "sha256:upgrade-before");
    f.escrow
        .attest_term(&grant_disputed, &0, &Some(evidence.clone()));
    f.escrow.dispute_term(&grant_disputed, &0);
    f.advance(WINDOW + 1);
    f.escrow.release_term(&grant_active, &0);

    let grants = [grant_active, grant_disputed, grant_scheduled, grant_pending];
    let grants_before: Vec<Grant> = grants.iter().map(|id| f.escrow.get_grant(id)).collect();
    let terms_before = [
        f.escrow.get_terms(&grant_active),
        f.escrow.get_terms(&grant_disputed),
        f.escrow.get_terms(&grant_scheduled),
        f.escrow.get_terms(&grant_pending),
    ];
    let counts_before: Vec<TermCounts> = grants.iter().map(|id| f.escrow.term_counts(id)).collect();
    let locked_before: Vec<i128> = grants.iter().map(|id| f.escrow.locked_amount(id)).collect();
    let settings_before: Vec<GrantSettings> = grants
        .iter()
        .map(|id| f.escrow.get_grant_settings(id))
        .collect();
    let schedule_before = f.escrow.get_schedule(&grant_scheduled);
    let dispute_before = f.escrow.get_dispute(&grant_disputed, &0);
    let portfolio_before = f.escrow.get_sponsor_portfolio(&f.sponsor);
    let analytics_before = f.escrow.analytics();
    let config_before = f.escrow.get_config();
    let version_before = f.escrow.version();
    let next_grant_id_before = f.escrow.next_grant_id();
    let sponsor_count_before = f.escrow.sponsor_grant_count(&f.sponsor);
    let sponsor_grants_before = f.escrow.grants_by_sponsor(&f.sponsor, &0, &50);
    let beneficiary_grants_before = f.escrow.beneficiary_grants(&f.beneficiary);
    let institution_grants_before = f.escrow.grants_by_institution(&f.institution);
    let attester_before = f.escrow.get_attester(&f.institution);
    let token_balance_before = f.token.balance(&f.escrow.address);
    let payout_before = f.token.balance(&f.payout);
    let total_locked_before = f.escrow.total_locked_value();
    let total_released_before = f.escrow.total_released_value();
    let total_refunded_before = f.escrow.total_refunded_value();
    let active_count_before = f.escrow.active_grant_count();
    let released_terms_before = f.escrow.released_term_count();
    let avg_release_before = f.escrow.average_time_to_release();

    // The timelocked upgrade itself.
    f.escrow.propose_upgrade(&v2_hash);
    let pending = f.escrow.pending_upgrade().expect("proposal recorded");
    assert_eq!(pending.wasm_hash, v2_hash);
    assert_eq!(
        pending.executable_after,
        f.env.ledger().timestamp() + UPGRADE_TIMELOCK_SECS
    );
    let err = escrow_err(f.escrow.try_apply_upgrade());
    assert_eq!(err, EscrowError::UpgradeTimelockActive);

    f.advance(UPGRADE_TIMELOCK_SECS);
    f.escrow.apply_upgrade();
    assert!(f.escrow.pending_upgrade().is_none());

    // Everything written by v1 reads back identically under v2.
    assert_eq!(f.escrow.version(), version_before);
    assert_config_unchanged(&config_before, &f.escrow.get_config());
    for (position, id) in grants.iter().enumerate() {
        assert_grant_unchanged(&grants_before[position], &f.escrow.get_grant(id));
        let terms_after = f.escrow.get_terms(id);
        assert_eq!(terms_after.len(), terms_before[position].len());
        for term_index in 0..terms_after.len() {
            assert_term_unchanged(
                &terms_before[position].get(term_index).expect("term before"),
                &terms_after.get(term_index).expect("term after"),
            );
        }
        assert_eq!(f.escrow.term_counts(id), counts_before[position]);
        assert_eq!(f.escrow.locked_amount(id), locked_before[position]);
        assert_eq!(f.escrow.get_grant_settings(id), settings_before[position]);
    }
    assert_eq!(f.escrow.get_schedule(&grant_scheduled), schedule_before);
    assert_eq!(f.escrow.get_dispute(&grant_disputed, &0), dispute_before);
    assert_eq!(f.escrow.get_sponsor_portfolio(&f.sponsor), portfolio_before);
    assert_eq!(f.escrow.analytics(), analytics_before);
    assert_eq!(f.escrow.next_grant_id(), next_grant_id_before);
    assert_eq!(
        f.escrow.sponsor_grant_count(&f.sponsor),
        sponsor_count_before
    );
    assert_eq!(
        f.escrow.grants_by_sponsor(&f.sponsor, &0, &50),
        sponsor_grants_before
    );
    assert_eq!(
        f.escrow.beneficiary_grants(&f.beneficiary),
        beneficiary_grants_before
    );
    assert_eq!(
        f.escrow.grants_by_institution(&f.institution),
        institution_grants_before
    );
    assert_eq!(f.escrow.get_attester(&f.institution), attester_before);
    assert_eq!(f.escrow.get_attester(&f.institution), Some(attester));
    assert_eq!(f.token.balance(&f.escrow.address), token_balance_before);
    assert_eq!(f.escrow.total_locked_value(), total_locked_before);
    assert_eq!(f.escrow.total_released_value(), total_released_before);
    assert_eq!(f.escrow.total_refunded_value(), total_refunded_before);
    assert_eq!(f.escrow.active_grant_count(), active_count_before);
    assert_eq!(f.escrow.released_term_count(), released_terms_before);
    assert_eq!(f.escrow.average_time_to_release(), avg_release_before);
    assert_eq!(
        f.escrow.get_term(&grant_active, &0).status,
        TermStatus::Released
    );
    assert_eq!(
        f.escrow.get_term(&grant_disputed, &0).evidence_hash,
        Some(evidence)
    );
    assert_eq!(f.token.balance(&f.payout), payout_before);

    // Existing active state still moves through every path after the upgrade.
    f.escrow.release_term(&grant_scheduled, &0);
    assert_eq!(
        f.escrow.get_term(&grant_scheduled, &0).status,
        TermStatus::Released
    );

    f.escrow.resolve_dispute(&grant_disputed, &0, &true);
    assert_eq!(
        f.escrow.get_term(&grant_disputed, &0).status,
        TermStatus::Released
    );
    assert_eq!(f.escrow.get_grant(&grant_disputed).next_term, 1);

    f.escrow.attest_term(
        &grant_active,
        &1,
        &Some(String::from_str(&f.env, "sha256:after")),
    );
    f.advance(WINDOW + 1);
    f.escrow.release_term(&grant_active, &1);
    assert_eq!(
        f.escrow.get_term(&grant_active, &1).status,
        TermStatus::Released
    );
    assert_eq!(f.escrow.get_grant(&grant_active).next_term, 2);

    f.escrow.cancel_grant(&grant_pending);
    assert_eq!(
        f.escrow.get_grant(&grant_pending).status,
        GrantStatus::Cancelled
    );

    let cloned = f.escrow.create_grant_from_template(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &f.token.address,
        &template_id,
    );
    assert_eq!(f.escrow.get_grant(&cloned).terms_total, 2);
    assert_eq!(f.escrow.get_grant(&cloned).term_amount, TERM_AMOUNT);
    assert_eq!(f.escrow.get_grant(&cloned).status, GrantStatus::Active);

    // Three terms were paid after the upgrade: scheduled term 0, disputed
    // term 0, and active term 1. The active term 0 payout is in payout_before.
    assert_eq!(f.token.balance(&f.payout), payout_before + 3 * TERM_AMOUNT);
}

impl Fixture {
    fn advance(&self, seconds: u64) {
        let now = self.env.ledger().timestamp();
        self.env.ledger().with_mut(|l| l.timestamp = now + seconds);
    }
}
