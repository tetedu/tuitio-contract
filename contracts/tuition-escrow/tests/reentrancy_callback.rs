//! Callback-based reentrancy test for the escrow's token-transfer guard (#104).
//!
//! The mock token calls `release_term` back into the escrow while the outer
//! `release_term` is inside its token transfer. This proves the guard set by
//! the outer call stops a real nested call, not only a pre-set storage flag.
//!
//! The Soroban host rejects direct cross-contract re-entry before contract
//! code runs, so the token invokes the escrow entrypoint in the escrow's test
//! frame to simulate a runtime that permits re-entry. The guard entry itself
//! is set by the outer `release_term` in its normal execution path.

use institution_registry::{InstitutionRegistry, InstitutionRegistryClient};
use soroban_sdk::{
    contract, contractimpl, contracttype,
    testutils::{Address as _, EnvTestConfig, Ledger as _},
    Address, Env, String,
};
use tuition_escrow::{EscrowError, GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};

const TERM_AMOUNT: i128 = 50_0000000;
const TERMS: u32 = 2;
const WINDOW: u64 = 7 * 24 * 60 * 60;
const FUNDING: i128 = 100_000_000_000;

#[contract]
pub struct CallbackToken;

#[contracttype]
#[derive(Clone)]
enum TokenKey {
    Balance(Address),
    Callback,
    CallbackError,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Callback {
    pub escrow: Address,
    pub grant_id: u64,
    pub term_index: u32,
}

#[contractimpl]
impl CallbackToken {
    pub fn mint(env: Env, to: Address, amount: i128) {
        let key = TokenKey::Balance(to);
        let current: i128 = env.storage().persistent().get(&key).unwrap_or(0);
        env.storage().persistent().set(&key, &(current + amount));
    }

    /// The escrow proves an address answers the token interface before it
    /// moves funds into it, so the mock has to answer this too.
    pub fn decimals(_env: Env) -> u32 {
        7
    }

    pub fn balance(env: Env, id: Address) -> i128 {
        env.storage()
            .persistent()
            .get(&TokenKey::Balance(id))
            .unwrap_or(0)
    }

    pub fn set_callback(env: Env, escrow: Address, grant_id: u64, term_index: u32) {
        env.storage().persistent().set(
            &TokenKey::Callback,
            &Callback {
                escrow,
                grant_id,
                term_index,
            },
        );
    }

    pub fn callback_error(env: Env) -> u32 {
        env.storage()
            .persistent()
            .get(&TokenKey::CallbackError)
            .unwrap_or(0)
    }

    pub fn transfer(env: Env, from: Address, to: Address, amount: i128) {
        let from_key = TokenKey::Balance(from);
        let from_balance: i128 = env.storage().persistent().get(&from_key).unwrap_or(0);
        env.storage()
            .persistent()
            .set(&from_key, &(from_balance - amount));

        let to_key = TokenKey::Balance(to);
        let to_balance: i128 = env.storage().persistent().get(&to_key).unwrap_or(0);
        env.storage()
            .persistent()
            .set(&to_key, &(to_balance + amount));

        if let Some(callback) = env
            .storage()
            .persistent()
            .get::<_, Callback>(&TokenKey::Callback)
        {
            // Clear the callback first so a broken guard cannot recurse forever.
            env.storage().persistent().remove(&TokenKey::Callback);

            // The host blocks direct cross-contract re-entry before contract
            // code runs, so simulate a runtime that allows it by invoking the
            // escrow entrypoint in the escrow's test frame while the outer
            // release_term is paused inside transfer.
            let error = env.as_contract(&callback.escrow, || {
                match TuitionEscrow::release_term(
                    env.clone(),
                    callback.grant_id,
                    callback.term_index,
                ) {
                    Err(err) => err as u32,
                    Ok(()) => 0,
                }
            });
            env.storage()
                .persistent()
                .set(&TokenKey::CallbackError, &error);
        }
    }
}

struct Fixture {
    env: Env,
    escrow: TuitionEscrowClient<'static>,
    token: CallbackTokenClient<'static>,
    sponsor: Address,
    school_payout: Address,
    grant_id: u64,
}

fn setup() -> Fixture {
    let env = Env::new_with_config(EnvTestConfig {
        capture_snapshot_at_drop: false,
    });
    env.mock_all_auths();

    let registry_admin = Address::generate(&env);
    let escrow_admin = Address::generate(&env);
    let sponsor = Address::generate(&env);
    let beneficiary = Address::generate(&env);
    let institution = Address::generate(&env);
    let school_payout = Address::generate(&env);

    let registry_id = env.register(InstitutionRegistry, ());
    let registry = InstitutionRegistryClient::new(&env, &registry_id);
    registry.initialize(&registry_admin);

    let escrow_id = env.register(TuitionEscrow, ());
    let escrow = TuitionEscrowClient::new(&env, &escrow_id);
    escrow.initialize(&escrow_admin, &registry_id, &WINDOW);
    // Reputation reports are only accepted from an escrow the registry knows.
    registry.set_escrow(&escrow_id);

    let token_id = env.register(CallbackToken, ());
    let token = CallbackTokenClient::new(&env, &token_id);
    escrow.allow_token(&token_id);
    token.mint(&sponsor, &FUNDING);

    registry.register(
        &institution,
        &school_payout,
        &String::from_str(&env, "Callback Test School"),
        &String::from_str(&env, "RW"),
    );
    registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
    registry.begin_verification(&institution);
    registry.verify(&institution);

    env.ledger().set_timestamp(1_700_000_000);
    let grant_id = escrow.create_grant(
        &sponsor,
        &beneficiary,
        &institution,
        &token_id,
        &TERM_AMOUNT,
        &TERMS,
        &None,
    );

    Fixture {
        env,
        escrow,
        token,
        sponsor,
        school_payout,
        grant_id,
    }
}

#[test]
fn nested_release_during_token_transfer_is_blocked_by_reentrancy_guard() {
    let f = setup();

    f.escrow.attest_term(&f.grant_id, &0, &None);
    let now = f.env.ledger().timestamp();
    f.env
        .ledger()
        .with_mut(|ledger| ledger.timestamp = now + WINDOW + 1);

    f.token.set_callback(&f.escrow.address, &f.grant_id, &0);
    f.escrow.release_term(&f.grant_id, &0);

    assert_eq!(
        f.token.callback_error(),
        EscrowError::Reentrancy as u32,
        "nested release_term must return Reentrancy"
    );
    assert_eq!(
        f.token.balance(&f.school_payout),
        TERM_AMOUNT,
        "the outer release must pay exactly once"
    );
    assert_eq!(
        f.token.balance(&f.escrow.address),
        TERM_AMOUNT,
        "one term remains escrowed for the second term"
    );
    assert_eq!(
        f.token.balance(&f.sponsor),
        FUNDING - TERM_AMOUNT * i128::from(TERMS)
    );

    let term = f.escrow.get_term(&f.grant_id, &0);
    assert_eq!(term.status, TermStatus::Released);
    let grant = f.escrow.get_grant(&f.grant_id);
    assert_eq!(grant.next_term, 1);
    assert_eq!(grant.status, GrantStatus::Active);
}
