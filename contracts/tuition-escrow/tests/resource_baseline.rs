//! Per-entrypoint resource baseline for the tuition-escrow contract.
//!
//! Every exported entrypoint is invoked once on a deterministic native fixture
//! after `reset_unlimited` and measured with the SDK invocation meter. The
//! committed baseline in `tests/resource_baseline.tsv` records the CPU
//! instructions and memory bytes observed for each call.
//!
//! Normal test runs fail when:
//! - the baseline file is missing or has extra/missing entrypoint names;
//! - the built wasm exports an entrypoint with no benchmark or baseline entry;
//! - an entrypoint uses more than 10% more CPU instructions or memory than its
//!   baseline.
//!
//! Regenerate after an intentional cost change with:
//!
//! ```text
//! UPDATE_RESOURCE_BASELINE=1 cargo test -p tuition-escrow --test resource_baseline
//! ```

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use common::{setup, Fixture, TERMS, TERM_AMOUNT, TIER1, TIER3, WINDOW};
use soroban_sdk::{testutils::Address as _, token, vec, Address, BytesN, Env};
use stellar_xdr::ScSpecEntry;
use tuition_escrow::{TuitionEscrow, TuitionEscrowClient, UPGRADE_TIMELOCK_SECS};

const BASELINE_REL: &str = "tests/resource_baseline.tsv";
const UPDATE_ENV: &str = "UPDATE_RESOURCE_BASELINE";
const TOLERANCE_PERCENT: i64 = 10;

const ENTRYPOINTS: &[(&str, &str)] = &[
    ("accept_admin", "Accept a pending admin handover"),
    (
        "active_amendment",
        "Read the active amendment id for a grant",
    ),
    ("active_grant_count", "Read the number of active grants"),
    ("allow_token", "Add a token to the allowlist"),
    ("analytics", "Read aggregate escrow analytics"),
    ("apply_upgrade", "Apply a timelocked wasm upgrade"),
    ("approve_amendment", "Approve an amendment as a grant party"),
    ("archive", "Archive a finished grant"),
    ("attest_term", "Attest the next grant term"),
    (
        "average_time_to_release",
        "Read average seconds from attestation to release",
    ),
    ("beneficiary_grants", "List grant ids for a beneficiary"),
    ("cancel_admin_proposal", "Cancel a pending admin handover"),
    ("cancel_amendment", "Cancel a pending amendment"),
    (
        "cancel_grant",
        "Cancel an active grant and refund remaining terms",
    ),
    ("cancel_recovery", "Cancel a pending emergency recovery"),
    ("cancel_upgrade", "Cancel a pending upgrade"),
    ("clone_grant", "Clone an existing grant under a new sponsor"),
    (
        "create_dependent_grant",
        "Create a grant dependent on an earlier grant",
    ),
    ("create_grant", "Create a standard grant"),
    (
        "create_grant_from_template",
        "Create a grant from a stored template",
    ),
    (
        "create_multi_token_grant",
        "Create a grant with per-term tokens",
    ),
    (
        "create_scheduled_grant",
        "Create a grant with timed unlock terms",
    ),
    ("create_template", "Store a reusable grant template"),
    ("dispute_term", "Open a dispute on an attested term"),
    ("escalate_to_admin", "Escalate an overdue dispute to tier 3"),
    (
        "escalate_to_mediator",
        "Escalate an overdue dispute to tier 2",
    ),
    ("execute_amendment", "Execute a fully approved amendment"),
    ("execute_recovery", "Execute an elapsed emergency recovery"),
    ("extend_grant", "Extend a grant by additional funded terms"),
    ("get_amendment", "Read an amendment by id"),
    ("get_archived_grant", "Read an archived grant summary"),
    ("get_attester", "Read an institution's attester delegate"),
    ("get_config", "Read the escrow configuration"),
    ("get_dispute", "Read a term dispute record"),
    ("get_dispute_tiers", "Read the dispute tier configuration"),
    ("get_grant", "Read a grant record with derived totals"),
    (
        "get_grant_rate_limit",
        "Read the sponsor grant rate limit config",
    ),
    ("get_grant_settings", "Read per-grant settings"),
    ("get_max_batch_size", "Read the configured batch limit"),
    ("get_mediator", "Read the configured mediator"),
    ("get_recovery", "Read a pending recovery proposal"),
    ("get_schedule", "Read a scheduled grant's unlock times"),
    (
        "get_sponsor_portfolio",
        "Read a sponsor's portfolio aggregates",
    ),
    ("get_term", "Read one term record"),
    ("get_terms", "Read every term record of a grant"),
    ("grants_by_institution", "List grant ids for an institution"),
    ("grants_by_sponsor", "Page through a sponsor's grant ids"),
    ("initialize", "Initialize a fresh escrow contract"),
    ("is_paused", "Read the circuit-breaker flag"),
    ("is_token_allowed", "Check whether a token is allowed"),
    ("locked_amount", "Read a grant's remaining locked amount"),
    ("next_amendment_id", "Read the next amendment id"),
    ("next_grant_id", "Read the next grant id"),
    ("pause", "Engage the circuit breaker"),
    ("pending_admin", "Read the pending admin address"),
    ("pending_upgrade", "Read the pending upgrade proposal"),
    ("propose_admin", "Propose an admin handover"),
    ("propose_amendment", "Propose a grant amendment"),
    ("propose_recovery", "Propose an emergency recovery"),
    ("propose_upgrade", "Propose a wasm upgrade"),
    (
        "prune",
        "Delete a finished grant's records without archiving",
    ),
    ("releasable_terms", "Count currently releasable terms"),
    ("release_partial", "Partially release a due term"),
    ("release_term", "Release a due term in full"),
    (
        "released_term_count",
        "Read the cumulative released term count",
    ),
    ("remove_token", "Remove a token from the allowlist"),
    ("resolve_dispute", "Resolve a tier-1 dispute as admin"),
    ("resolve_tier1", "Auto-resolve an overdue tier-1 dispute"),
    ("resolve_tier2", "Resolve a tier-2 dispute as mediator"),
    ("resolve_tier3", "Resolve a tier-3 dispute as admin"),
    (
        "resolve_tier3_default",
        "Refund a tier-3 dispute after its deadline",
    ),
    ("revoke_attester", "Revoke an institution's attester"),
    ("set_attester", "Set an institution's attester"),
    (
        "set_dispute_tiers",
        "Replace dispute tier timeouts and outcome",
    ),
    ("set_grant_rate_limit", "Set the sponsor grant rate limit"),
    ("set_max_batch_size", "Set the batch size limit"),
    ("set_mediator", "Set or clear the mediator"),
    ("settleable", "Filter grant ids with a settleable term"),
    ("sponsor_grant_count", "Read a sponsor's grant count"),
    ("sweep", "Settle a batch of due grants"),
    ("term_counts", "Read grouped term status counts"),
    ("total_disputed", "Read a grant's total disputed amount"),
    (
        "total_locked_value",
        "Read total value locked across active grants",
    ),
    ("total_refunded", "Read a grant's total refunded amount"),
    ("total_refunded_value", "Read cumulative refunded value"),
    ("total_released", "Read a grant's total released amount"),
    ("total_released_value", "Read cumulative released value"),
    ("unpause", "Disengage the circuit breaker"),
    ("version", "Read the contract version string"),
];

struct Measurement {
    name: String,
    cpu: i64,
    mem: i64,
    description: String,
}

struct BaselineEntry {
    cpu: i64,
    mem: i64,
}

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
    let candidates = [
        workspace_root.join("out/tuition_escrow.wasm"),
        workspace_root.join("target/wasm-optimized/tuition_escrow.wasm"),
        workspace_root.join("target/wasm32v1-none/release/tuition_escrow.wasm"),
    ];
    candidates
        .iter()
        .filter(|path| path.exists())
        .min_by_key(|path| fs::metadata(path).map(|m| m.len()).unwrap_or(u64::MAX))
        .cloned()
        .unwrap_or_else(|| candidates[2].clone())
}

fn wasm_bytes() -> Vec<u8> {
    let path = wasm_path();
    fs::read(&path).unwrap_or_else(|err| {
        panic!(
            "could not read wasm artifact at {}: {err}\n\
             Build it first with `stellar contract build` or \
             `cargo build --release --target wasm32v1-none -p tuition-escrow`.",
            path.display()
        )
    })
}

fn exported_entrypoints() -> Vec<String> {
    let wasm = wasm_bytes();
    let entries = soroban_spec::read::from_wasm(&wasm)
        .unwrap_or_else(|err| panic!("could not read contract spec from wasm: {err}"));
    let mut names: Vec<String> = entries
        .iter()
        .filter_map(|entry| match entry {
            ScSpecEntry::FunctionV0(function) => Some(function.name.to_utf8_string_lossy()),
            _ => None,
        })
        .collect();
    names.sort();
    names
}

fn measure<T>(env: &Env, call: impl FnOnce() -> T) -> (i64, i64) {
    env.cost_estimate().budget().reset_unlimited();
    let _ = call();
    let resources = env.cost_estimate().resources();
    assert!(
        resources.instructions > 0,
        "measured invocation reported zero instructions"
    );
    (resources.instructions, resources.mem_bytes)
}

fn new_grant(f: &Fixture<'_>) -> u64 {
    f.create()
}

fn new_scheduled_grant(f: &Fixture<'_>) -> u64 {
    let now = f.env.ledger().timestamp();
    let unlock_times = vec![&f.env, now + 3_600, now + 7_200];
    f.escrow.create_scheduled_grant(
        &f.sponsor,
        &f.beneficiary,
        &f.institution,
        &f.token.address,
        &TERM_AMOUNT,
        &unlock_times,
    )
}

fn proposed_amendment(f: &Fixture<'_>, grant_id: u64) -> u64 {
    f.escrow.propose_amendment(
        &f.sponsor,
        &grant_id,
        &Some(TERM_AMOUNT + 1_0000000),
        &None,
        &None,
        &None,
    )
}

fn disputed_grant(f: &Fixture<'_>) -> u64 {
    let grant_id = new_grant(f);
    f.dispute(grant_id, 0);
    grant_id
}

fn released_grant(f: &Fixture<'_>) -> u64 {
    let grant_id = new_grant(f);
    f.attest_and_wait(grant_id, 0);
    f.escrow.release_term(&grant_id, &0);
    grant_id
}

fn due_grant(f: &Fixture<'_>) -> u64 {
    let grant_id = new_grant(f);
    f.attest_and_wait(grant_id, 0);
    grant_id
}

fn fresh_env() -> Env {
    let env = Env::new_with_config(soroban_sdk::testutils::EnvTestConfig {
        capture_snapshot_at_drop: false,
    });
    env.mock_all_auths();
    env
}

fn run_entrypoint(name: &str) -> (i64, i64) {
    match name {
        "initialize" => {
            let env = fresh_env();
            let escrow_id = env.register(TuitionEscrow, ());
            let escrow = TuitionEscrowClient::new(&env, &escrow_id);
            let admin = Address::generate(&env);
            let registry = Address::generate(&env);
            measure(&env, || escrow.initialize(&admin, &registry, &WINDOW))
        }
        "apply_upgrade" => {
            let f = setup();
            let wasm = wasm_bytes();
            let wasm_hash = f.env.deployer().upload_contract_wasm(wasm.as_slice());
            f.escrow.propose_upgrade(&wasm_hash);
            f.advance(UPGRADE_TIMELOCK_SECS);
            measure(&f.env, || f.escrow.apply_upgrade())
        }
        _ => {
            let f = setup();
            match name {
                "accept_admin" => {
                    let new_admin = Address::generate(&f.env);
                    f.escrow.propose_admin(&new_admin);
                    measure(&f.env, || f.escrow.accept_admin())
                }
                "active_amendment" => {
                    let grant_id = new_grant(&f);
                    proposed_amendment(&f, grant_id);
                    measure(&f.env, || f.escrow.active_amendment(&grant_id))
                }
                "active_grant_count" => {
                    new_grant(&f);
                    measure(&f.env, || f.escrow.active_grant_count())
                }
                "allow_token" => {
                    let sac = f
                        .env
                        .register_stellar_asset_contract_v2(Address::generate(&f.env));
                    let token_id = sac.address();
                    measure(&f.env, || f.escrow.allow_token(&token_id))
                }
                "analytics" => {
                    new_grant(&f);
                    measure(&f.env, || f.escrow.analytics())
                }
                "approve_amendment" => {
                    let grant_id = new_grant(&f);
                    let amendment_id = proposed_amendment(&f, grant_id);
                    measure(&f.env, || {
                        f.escrow.approve_amendment(&f.institution, &amendment_id)
                    })
                }
                "archive" => {
                    let grant_id = new_grant(&f);
                    f.escrow.cancel_grant(&grant_id);
                    let ids = vec![&f.env, grant_id];
                    measure(&f.env, || f.escrow.archive(&ids))
                }
                "attest_term" => {
                    let grant_id = new_grant(&f);
                    measure(&f.env, || f.escrow.attest_term(&grant_id, &0, &None))
                }
                "average_time_to_release" => {
                    released_grant(&f);
                    measure(&f.env, || f.escrow.average_time_to_release())
                }
                "beneficiary_grants" => {
                    new_grant(&f);
                    measure(&f.env, || f.escrow.beneficiary_grants(&f.beneficiary))
                }
                "cancel_admin_proposal" => {
                    let new_admin = Address::generate(&f.env);
                    f.escrow.propose_admin(&new_admin);
                    measure(&f.env, || f.escrow.cancel_admin_proposal())
                }
                "cancel_amendment" => {
                    let grant_id = new_grant(&f);
                    let amendment_id = proposed_amendment(&f, grant_id);
                    measure(&f.env, || {
                        f.escrow.cancel_amendment(&f.sponsor, &amendment_id)
                    })
                }
                "cancel_grant" => {
                    let grant_id = new_grant(&f);
                    measure(&f.env, || f.escrow.cancel_grant(&grant_id))
                }
                "cancel_recovery" => {
                    let grant_id = new_grant(&f);
                    let recipient = Address::generate(&f.env);
                    f.escrow.propose_recovery(&grant_id, &recipient);
                    measure(&f.env, || f.escrow.cancel_recovery(&grant_id, &f.sponsor))
                }
                "cancel_upgrade" => {
                    let hash = BytesN::from_array(&f.env, &[0u8; 32]);
                    f.escrow.propose_upgrade(&hash);
                    measure(&f.env, || f.escrow.cancel_upgrade())
                }
                "clone_grant" => {
                    let source_id = new_grant(&f);
                    measure(&f.env, || {
                        f.escrow.clone_grant(&source_id, &f.sponsor, &f.institution)
                    })
                }
                "create_dependent_grant" => {
                    let parent_id = new_grant(&f);
                    measure(&f.env, || {
                        f.escrow.create_dependent_grant(
                            &f.sponsor,
                            &f.beneficiary,
                            &f.institution,
                            &f.token.address,
                            &TERM_AMOUNT,
                            &TERMS,
                            &None,
                            &parent_id,
                        )
                    })
                }
                "create_grant" => measure(&f.env, || {
                    f.escrow.create_grant(
                        &f.sponsor,
                        &f.beneficiary,
                        &f.institution,
                        &f.token.address,
                        &TERM_AMOUNT,
                        &TERMS,
                        &None,
                    )
                }),
                "create_grant_from_template" => {
                    let template_id = f.escrow.create_template(&f.sponsor, &TERM_AMOUNT, &TERMS);
                    measure(&f.env, || {
                        f.escrow.create_grant_from_template(
                            &f.sponsor,
                            &f.beneficiary,
                            &f.institution,
                            &f.token.address,
                            &template_id,
                        )
                    })
                }
                "create_multi_token_grant" => {
                    let sac = f
                        .env
                        .register_stellar_asset_contract_v2(Address::generate(&f.env));
                    let second_token = sac.address();
                    token::StellarAssetClient::new(&f.env, &second_token)
                        .mint(&f.sponsor, &TERM_AMOUNT);
                    f.escrow.allow_token(&second_token);
                    let tokens = vec![&f.env, f.token.address.clone(), second_token];
                    let amounts = vec![&f.env, TERM_AMOUNT, TERM_AMOUNT];
                    measure(&f.env, || {
                        f.escrow.create_multi_token_grant(
                            &f.sponsor,
                            &f.beneficiary,
                            &f.institution,
                            &tokens,
                            &amounts,
                        )
                    })
                }
                "create_scheduled_grant" => measure(&f.env, || new_scheduled_grant(&f)),
                "create_template" => measure(&f.env, || {
                    f.escrow.create_template(&f.sponsor, &TERM_AMOUNT, &TERMS)
                }),
                "dispute_term" => {
                    let grant_id = new_grant(&f);
                    f.escrow.attest_term(&grant_id, &0, &None);
                    measure(&f.env, || f.escrow.dispute_term(&grant_id, &0))
                }
                "escalate_to_admin" => {
                    f.configure_tiers(None, false, i128::MAX);
                    let grant_id = disputed_grant(&f);
                    f.advance(TIER1 + 1);
                    measure(&f.env, || {
                        f.escrow.escalate_to_admin(&f.sponsor, &grant_id, &0)
                    })
                }
                "escalate_to_mediator" => {
                    f.configure_tiers(Some(f.mediator.clone()), false, i128::MAX);
                    let grant_id = disputed_grant(&f);
                    f.advance(TIER1 + 1);
                    measure(&f.env, || {
                        f.escrow.escalate_to_mediator(&f.sponsor, &grant_id, &0)
                    })
                }
                "execute_amendment" => {
                    let grant_id = new_grant(&f);
                    let amendment_id = proposed_amendment(&f, grant_id);
                    f.escrow.approve_amendment(&f.institution, &amendment_id);
                    measure(&f.env, || f.escrow.execute_amendment(&amendment_id))
                }
                "execute_recovery" => {
                    let grant_id = new_grant(&f);
                    let recipient = Address::generate(&f.env);
                    f.escrow.propose_recovery(&grant_id, &recipient);
                    f.advance(WINDOW + 1);
                    measure(&f.env, || f.escrow.execute_recovery(&grant_id))
                }
                "extend_grant" => {
                    let grant_id = new_grant(&f);
                    measure(&f.env, || f.escrow.extend_grant(&grant_id, &1))
                }
                "get_amendment" => {
                    let grant_id = new_grant(&f);
                    let amendment_id = proposed_amendment(&f, grant_id);
                    measure(&f.env, || f.escrow.get_amendment(&amendment_id))
                }
                "get_archived_grant" => {
                    let grant_id = new_grant(&f);
                    f.escrow.cancel_grant(&grant_id);
                    let ids = vec![&f.env, grant_id];
                    f.escrow.archive(&ids);
                    measure(&f.env, || f.escrow.get_archived_grant(&grant_id))
                }
                "get_attester" => {
                    let attester = Address::generate(&f.env);
                    f.escrow.set_attester(&f.institution, &attester);
                    measure(&f.env, || f.escrow.get_attester(&f.institution))
                }
                "get_config" => measure(&f.env, || f.escrow.get_config()),
                "get_dispute" => {
                    let grant_id = disputed_grant(&f);
                    measure(&f.env, || f.escrow.get_dispute(&grant_id, &0))
                }
                "get_dispute_tiers" => measure(&f.env, || f.escrow.get_dispute_tiers()),
                "get_grant" => {
                    let grant_id = new_grant(&f);
                    measure(&f.env, || f.escrow.get_grant(&grant_id))
                }
                "get_grant_rate_limit" => measure(&f.env, || f.escrow.get_grant_rate_limit()),
                "get_grant_settings" => {
                    let grant_id = new_grant(&f);
                    measure(&f.env, || f.escrow.get_grant_settings(&grant_id))
                }
                "get_max_batch_size" => measure(&f.env, || f.escrow.get_max_batch_size()),
                "get_mediator" => {
                    f.set_mediator(Some(f.mediator.clone()));
                    measure(&f.env, || f.escrow.get_mediator())
                }
                "get_recovery" => {
                    let grant_id = new_grant(&f);
                    let recipient = Address::generate(&f.env);
                    f.escrow.propose_recovery(&grant_id, &recipient);
                    measure(&f.env, || f.escrow.get_recovery(&grant_id))
                }
                "get_schedule" => {
                    let grant_id = new_scheduled_grant(&f);
                    measure(&f.env, || f.escrow.get_schedule(&grant_id))
                }
                "get_sponsor_portfolio" => {
                    new_grant(&f);
                    measure(&f.env, || f.escrow.get_sponsor_portfolio(&f.sponsor))
                }
                "get_term" => {
                    let grant_id = new_grant(&f);
                    measure(&f.env, || f.escrow.get_term(&grant_id, &0))
                }
                "get_terms" => {
                    let grant_id = new_grant(&f);
                    measure(&f.env, || f.escrow.get_terms(&grant_id))
                }
                "grants_by_institution" => {
                    new_grant(&f);
                    measure(&f.env, || f.escrow.grants_by_institution(&f.institution))
                }
                "grants_by_sponsor" => {
                    new_grant(&f);
                    measure(&f.env, || f.escrow.grants_by_sponsor(&f.sponsor, &0, &10))
                }
                "is_paused" => measure(&f.env, || f.escrow.is_paused()),
                "is_token_allowed" => {
                    measure(&f.env, || f.escrow.is_token_allowed(&f.token.address))
                }
                "locked_amount" => {
                    let grant_id = new_grant(&f);
                    measure(&f.env, || f.escrow.locked_amount(&grant_id))
                }
                "next_amendment_id" => {
                    let grant_id = new_grant(&f);
                    proposed_amendment(&f, grant_id);
                    measure(&f.env, || f.escrow.next_amendment_id())
                }
                "next_grant_id" => {
                    new_grant(&f);
                    measure(&f.env, || f.escrow.next_grant_id())
                }
                "pause" => measure(&f.env, || f.escrow.pause()),
                "pending_admin" => {
                    let new_admin = Address::generate(&f.env);
                    f.escrow.propose_admin(&new_admin);
                    measure(&f.env, || f.escrow.pending_admin())
                }
                "pending_upgrade" => {
                    let hash = BytesN::from_array(&f.env, &[0u8; 32]);
                    f.escrow.propose_upgrade(&hash);
                    measure(&f.env, || f.escrow.pending_upgrade())
                }
                "propose_admin" => {
                    let new_admin = Address::generate(&f.env);
                    measure(&f.env, || f.escrow.propose_admin(&new_admin))
                }
                "propose_amendment" => {
                    let grant_id = new_grant(&f);
                    measure(&f.env, || proposed_amendment(&f, grant_id))
                }
                "propose_recovery" => {
                    let grant_id = new_grant(&f);
                    let recipient = Address::generate(&f.env);
                    measure(&f.env, || f.escrow.propose_recovery(&grant_id, &recipient))
                }
                "propose_upgrade" => {
                    let hash = BytesN::from_array(&f.env, &[0u8; 32]);
                    measure(&f.env, || f.escrow.propose_upgrade(&hash))
                }
                "prune" => {
                    let grant_id = new_grant(&f);
                    f.escrow.cancel_grant(&grant_id);
                    let ids = vec![&f.env, grant_id];
                    measure(&f.env, || f.escrow.prune(&ids))
                }
                "releasable_terms" => {
                    let grant_id = due_grant(&f);
                    measure(&f.env, || f.escrow.releasable_terms(&grant_id))
                }
                "release_partial" => {
                    let grant_id = due_grant(&f);
                    measure(&f.env, || {
                        f.escrow.release_partial(&grant_id, &0, &(TERM_AMOUNT / 2))
                    })
                }
                "release_term" => {
                    let grant_id = due_grant(&f);
                    measure(&f.env, || f.escrow.release_term(&grant_id, &0))
                }
                "released_term_count" => {
                    released_grant(&f);
                    measure(&f.env, || f.escrow.released_term_count())
                }
                "remove_token" => measure(&f.env, || f.escrow.remove_token(&f.token.address)),
                "resolve_dispute" => {
                    let grant_id = disputed_grant(&f);
                    measure(&f.env, || f.escrow.resolve_dispute(&grant_id, &0, &false))
                }
                "resolve_tier1" => {
                    f.configure_tiers(None, false, i128::MAX);
                    let grant_id = disputed_grant(&f);
                    f.advance(TIER1 + 1);
                    measure(&f.env, || f.escrow.resolve_tier1(&grant_id, &0))
                }
                "resolve_tier2" => {
                    f.configure_tiers(Some(f.mediator.clone()), false, i128::MAX);
                    let grant_id = disputed_grant(&f);
                    f.advance(TIER1 + 1);
                    f.escrow.escalate_to_mediator(&f.sponsor, &grant_id, &0);
                    measure(&f.env, || {
                        f.escrow.resolve_tier2(&f.mediator, &grant_id, &0, &false)
                    })
                }
                "resolve_tier3" => {
                    f.configure_tiers(None, false, i128::MAX);
                    let grant_id = disputed_grant(&f);
                    f.advance(TIER1 + 1);
                    f.escrow.escalate_to_admin(&f.sponsor, &grant_id, &0);
                    measure(&f.env, || f.escrow.resolve_tier3(&grant_id, &0, &false))
                }
                "resolve_tier3_default" => {
                    f.configure_tiers(None, false, i128::MAX);
                    let grant_id = disputed_grant(&f);
                    f.advance(TIER1 + 1);
                    f.escrow.escalate_to_admin(&f.sponsor, &grant_id, &0);
                    f.advance(TIER3 + 1);
                    measure(&f.env, || f.escrow.resolve_tier3_default(&grant_id, &0))
                }
                "revoke_attester" => {
                    let attester = Address::generate(&f.env);
                    f.escrow.set_attester(&f.institution, &attester);
                    measure(&f.env, || f.escrow.revoke_attester(&f.institution))
                }
                "set_attester" => {
                    let attester = Address::generate(&f.env);
                    measure(&f.env, || f.escrow.set_attester(&f.institution, &attester))
                }
                "set_dispute_tiers" => {
                    let config = f.tier_config(None, false, i128::MAX);
                    measure(&f.env, || f.escrow.set_dispute_tiers(&config))
                }
                "set_grant_rate_limit" => {
                    measure(&f.env, || f.escrow.set_grant_rate_limit(&100, &17_280))
                }
                "set_max_batch_size" => measure(&f.env, || f.escrow.set_max_batch_size(&10)),
                "set_mediator" => {
                    measure(&f.env, || f.escrow.set_mediator(&Some(f.mediator.clone())))
                }
                "settleable" => {
                    let grant_id = due_grant(&f);
                    let ids = vec![&f.env, grant_id];
                    measure(&f.env, || f.escrow.settleable(&ids))
                }
                "sponsor_grant_count" => {
                    new_grant(&f);
                    measure(&f.env, || f.escrow.sponsor_grant_count(&f.sponsor))
                }
                "sweep" => {
                    let grant_id = due_grant(&f);
                    let ids = vec![&f.env, grant_id];
                    measure(&f.env, || f.escrow.sweep(&ids))
                }
                "term_counts" => {
                    let grant_id = new_grant(&f);
                    measure(&f.env, || f.escrow.term_counts(&grant_id))
                }
                "total_disputed" => {
                    let grant_id = disputed_grant(&f);
                    measure(&f.env, || f.escrow.total_disputed(&grant_id))
                }
                "total_locked_value" => {
                    new_grant(&f);
                    measure(&f.env, || f.escrow.total_locked_value())
                }
                "total_refunded" => {
                    let grant_id = disputed_grant(&f);
                    f.escrow.resolve_dispute(&grant_id, &0, &false);
                    measure(&f.env, || f.escrow.total_refunded(&grant_id))
                }
                "total_refunded_value" => {
                    let grant_id = disputed_grant(&f);
                    f.escrow.resolve_dispute(&grant_id, &0, &false);
                    measure(&f.env, || f.escrow.total_refunded_value())
                }
                "total_released" => {
                    let grant_id = released_grant(&f);
                    measure(&f.env, || f.escrow.total_released(&grant_id))
                }
                "total_released_value" => {
                    released_grant(&f);
                    measure(&f.env, || f.escrow.total_released_value())
                }
                "unpause" => {
                    f.escrow.pause();
                    measure(&f.env, || f.escrow.unpause())
                }
                "version" => measure(&f.env, || f.escrow.version()),
                _ => panic!("no benchmark scenario for entrypoint `{name}`"),
            }
        }
    }
}

fn collect_measurements() -> Vec<Measurement> {
    ENTRYPOINTS
        .iter()
        .map(|(name, description)| {
            let (cpu, mem) = run_entrypoint(name);
            Measurement {
                name: (*name).to_string(),
                cpu,
                mem,
                description: (*description).to_string(),
            }
        })
        .collect()
}

fn baseline_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(BASELINE_REL)
}

fn parse_baseline(contents: &str) -> BTreeMap<String, BaselineEntry> {
    let mut map = BTreeMap::new();
    let mut saw_header = false;
    for (index, line) in contents.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !saw_header {
            assert_eq!(
                trimmed,
                "name\tcpu\tmem\tdescription",
                "baseline header at line {} is invalid",
                index + 1
            );
            saw_header = true;
            continue;
        }
        let mut parts = trimmed.splitn(4, '\t');
        let name = parts.next().expect("baseline row has name").to_string();
        let cpu: i64 = parts
            .next()
            .expect("baseline row has cpu")
            .parse()
            .unwrap_or_else(|err| panic!("invalid cpu for {name} at line {}: {err}", index + 1));
        let mem: i64 = parts
            .next()
            .expect("baseline row has mem")
            .parse()
            .unwrap_or_else(|err| panic!("invalid mem for {name} at line {}: {err}", index + 1));
        let _description = parts.next().unwrap_or("");
        let previous = map.insert(name.clone(), BaselineEntry { cpu, mem });
        assert!(
            previous.is_none(),
            "duplicate baseline row for {name} at line {}",
            index + 1
        );
    }
    assert!(saw_header, "baseline file is missing its header row");
    map
}

fn render_baseline(measurements: &[Measurement]) -> String {
    let mut out = String::from(
        "# Per-entrypoint resource baseline for tuition-escrow.\n\
         # Columns: name\\tcpu_instructions\\tmem_bytes\\tdescription\n\
         # Regenerate with:\n\
         #   UPDATE_RESOURCE_BASELINE=1 cargo test -p tuition-escrow --test resource_baseline\n\
         name\tcpu\tmem\tdescription\n",
    );
    for row in measurements {
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\n",
            row.name, row.cpu, row.mem, row.description
        ));
    }
    out
}

fn assert_matches_exported(measurements: &[Measurement]) {
    let exported = exported_entrypoints();
    let measured: Vec<String> = measurements.iter().map(|row| row.name.clone()).collect();
    let mut sorted_measured = measured.clone();
    sorted_measured.sort();

    let missing: Vec<&String> = exported
        .iter()
        .filter(|name| !sorted_measured.contains(name))
        .collect();
    let extra: Vec<&String> = sorted_measured
        .iter()
        .filter(|name| !exported.contains(name))
        .collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "resource benchmark coverage does not match the wasm exports.\n\
         Missing benchmarks: {missing:?}\n\
         Benchmarked names not exported by wasm: {extra:?}"
    );
}

#[test]
fn resource_baseline_matches_commit_and_stays_within_tolerance() {
    let measurements = collect_measurements();
    assert_matches_exported(&measurements);

    let path = baseline_path();
    if std::env::var(UPDATE_ENV).as_deref() == Ok("1") {
        fs::write(&path, render_baseline(&measurements))
            .unwrap_or_else(|err| panic!("could not write baseline {}: {err}", path.display()));
        println!(
            "wrote {} entrypoint baselines to {}",
            measurements.len(),
            path.display()
        );
        return;
    }

    let contents = fs::read_to_string(&path).unwrap_or_else(|err| {
        panic!(
            "could not read baseline at {}: {err}\n\
             Generate it with `{UPDATE_ENV}=1 cargo test -p tuition-escrow --test resource_baseline`.",
            path.display()
        )
    });
    let baseline = parse_baseline(&contents);
    let measured_names: BTreeMap<String, &Measurement> = measurements
        .iter()
        .map(|row| (row.name.clone(), row))
        .collect();

    let missing: Vec<&String> = measured_names
        .keys()
        .filter(|name| !baseline.contains_key(*name))
        .collect();
    let extra: Vec<&String> = baseline
        .keys()
        .filter(|name| !measured_names.contains_key(*name))
        .collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "resource baseline entrypoint set differs from the benchmark.\n\
         Missing from baseline: {missing:?}\n\
         Extra in baseline: {extra:?}\n\
         Regenerate with `{UPDATE_ENV}=1 cargo test -p tuition-escrow --test resource_baseline`."
    );

    let mut failures: Vec<String> = Vec::new();
    for row in &measurements {
        let expected = baseline
            .get(&row.name)
            .unwrap_or_else(|| panic!("missing baseline for {}", row.name));
        let max_cpu = expected.cpu * (100 + TOLERANCE_PERCENT) / 100;
        let max_mem = expected.mem * (100 + TOLERANCE_PERCENT) / 100;
        if row.cpu > max_cpu || row.mem > max_mem {
            failures.push(format!(
                "{}: cpu {} -> {} (baseline {}, +{}% allowed), mem {} -> {} (baseline {}, +{}% allowed)",
                row.name,
                expected.cpu,
                row.cpu,
                expected.cpu,
                TOLERANCE_PERCENT,
                expected.mem,
                row.mem,
                expected.mem,
                TOLERANCE_PERCENT
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "resource use regressed beyond {TOLERANCE_PERCENT}% of the committed baseline:\n{}",
        failures.join("\n")
    );
}
