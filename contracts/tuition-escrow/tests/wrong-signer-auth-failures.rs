//! Wrong-signer authentication tests for the escrow's guarded entry points (#54).
//!
//! Each guarded call is invoked with a matching authorization entry for a
//! different party. The host must reject the call because `require_auth` is
//! bound to the institution, sponsor, or admin address, not just any signer.

#![allow(clippy::inconsistent_digit_grouping)]

use institution_registry::{InstitutionRegistry, InstitutionRegistryClient, InstitutionStatus};
use soroban_sdk::{
    testutils::{Address as _, MockAuth, MockAuthInvoke},
    token, vec, Address, Env, IntoVal, String, Val,
};
use tuition_escrow::{GrantStatus, TermStatus, TuitionEscrow, TuitionEscrowClient};

const TERM_AMOUNT: i128 = 50_0000000;
const TERMS: u32 = 2;
const WINDOW: u64 = 7 * 24 * 60 * 60;
const SPONSOR_FUNDING: i128 = 1_000_0000000;

struct Fixture<'a> {
    env: Env,
    escrow: TuitionEscrowClient<'a>,
    registry: InstitutionRegistryClient<'a>,
    token: token::TokenClient<'a>,
    registry_admin: Address,
    escrow_admin: Address,
    sponsor: Address,
    beneficiary: Address,
    institution: Address,
    school_payout: Address,
}

fn setup() -> Fixture<'static> {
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
    token::StellarAssetClient::new(&env, &token_id).mint(&sponsor, &SPONSOR_FUNDING);
    escrow.allow_token(&token_id);

    registry.register(
        &institution,
        &school_payout,
        &String::from_str(&env, "Auth Test College"),
        &String::from_str(&env, "RW"),
    );
    registry.submit_documentation(&institution, &String::from_str(&env, "sha256:kyb-pack"));
    registry.begin_verification(&institution);
    registry.verify(&institution);

    Fixture {
        env: env.clone(),
        escrow,
        registry,
        token: token::TokenClient::new(&env, &token_id),
        registry_admin,
        escrow_admin,
        sponsor,
        beneficiary,
        institution,
        school_payout,
    }
}

impl Fixture<'_> {
    fn create(&self) -> u64 {
        self.escrow.create_grant(
            &self.sponsor,
            &self.beneficiary,
            &self.institution,
            &self.token.address,
            &TERM_AMOUNT,
            &TERMS,
            &None,
        )
    }
}

/// Install a single authorization entry for `wrong` that matches the call
/// shape. It intentionally does not authorize the address required by the
/// contract.
fn mock_wrong_auth(
    env: &Env,
    wrong: &Address,
    contract: &Address,
    fn_name: &str,
    args: soroban_sdk::Vec<Val>,
) {
    env.mock_auths(&[MockAuth {
        address: wrong,
        invoke: &MockAuthInvoke {
            contract,
            fn_name,
            args,
            sub_invokes: &[],
        },
    }]);
}

#[test]
fn attest_term_rejects_a_wrong_signer() {
    let f = setup();
    let grant_id = f.create();

    let args = (&grant_id, &0u32, Option::<String>::None).into_val(&f.env);
    mock_wrong_auth(
        &f.env,
        &f.beneficiary,
        &f.escrow.address,
        "attest_term",
        args,
    );

    let result = f.escrow.try_attest_term(&grant_id, &0, &None);
    assert!(result.is_err());
    assert_eq!(f.escrow.get_term(&grant_id, &0).status, TermStatus::Pending);
}

#[test]
fn dispute_term_rejects_a_wrong_signer() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);

    let args = (&grant_id, &0u32).into_val(&f.env);
    mock_wrong_auth(
        &f.env,
        &f.institution,
        &f.escrow.address,
        "dispute_term",
        args,
    );

    let result = f.escrow.try_dispute_term(&grant_id, &0);
    assert!(result.is_err());
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Attested
    );
}

#[test]
fn resolve_dispute_rejects_a_wrong_signer() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    f.escrow.dispute_term(&grant_id, &0);

    let args = (&grant_id, &0u32, &true).into_val(&f.env);
    mock_wrong_auth(
        &f.env,
        &f.sponsor,
        &f.escrow.address,
        "resolve_dispute",
        args,
    );

    let result = f.escrow.try_resolve_dispute(&grant_id, &0, &true);
    assert!(result.is_err());
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Disputed
    );
    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Active);
}

#[test]
fn cancel_grant_rejects_a_wrong_signer() {
    let f = setup();
    let grant_id = f.create();

    let args: soroban_sdk::Vec<Val> = vec![&f.env, grant_id.into_val(&f.env)];
    mock_wrong_auth(
        &f.env,
        &f.institution,
        &f.escrow.address,
        "cancel_grant",
        args,
    );

    let result = f.escrow.try_cancel_grant(&grant_id);
    assert!(result.is_err());
    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Active);
}

#[test]
fn unprivileged_call_sequences_cannot_reach_admin_or_institution_operations() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    f.escrow.dispute_term(&grant_id, &0);
    let incoming_admin = Address::generate(&f.env);
    f.registry.propose_admin(&incoming_admin);
    let intruder = Address::generate(&f.env);
    let new_payout = Address::generate(&f.env);

    let registry_id = f.registry.address.clone();
    let verify_args = (f.institution.clone(),).into_val(&f.env);
    mock_wrong_auth(&f.env, &intruder, &registry_id, "verify", verify_args);
    assert!(f.registry.try_verify(&f.institution).is_err());

    let suspend_args = (f.institution.clone(),).into_val(&f.env);
    mock_wrong_auth(&f.env, &intruder, &registry_id, "suspend", suspend_args);
    assert!(f.registry.try_suspend(&f.institution).is_err());

    let propose_args = (intruder.clone(),).into_val(&f.env);
    mock_wrong_auth(
        &f.env,
        &intruder,
        &registry_id,
        "propose_admin",
        propose_args,
    );
    assert!(f.registry.try_propose_admin(&intruder).is_err());

    mock_wrong_auth(
        &f.env,
        &intruder,
        &registry_id,
        "cancel_admin_proposal",
        soroban_sdk::Vec::new(&f.env),
    );
    assert!(f.registry.try_cancel_admin_proposal().is_err());

    mock_wrong_auth(
        &f.env,
        &intruder,
        &registry_id,
        "accept_admin",
        soroban_sdk::Vec::new(&f.env),
    );
    assert!(f.registry.try_accept_admin().is_err());

    let payout_args = (f.institution.clone(), new_payout.clone()).into_val(&f.env);
    mock_wrong_auth(
        &f.env,
        &intruder,
        &registry_id,
        "update_payout",
        payout_args,
    );
    assert!(f
        .registry
        .try_update_payout(&f.institution, &new_payout)
        .is_err());

    let contact_args = (
        f.institution.clone(),
        Option::<String>::None,
        Option::<String>::None,
    )
        .into_val(&f.env);
    mock_wrong_auth(
        &f.env,
        &intruder,
        &registry_id,
        "update_contact",
        contact_args,
    );
    assert!(f
        .registry
        .try_update_contact(&f.institution, &None, &None)
        .is_err());

    let resolve_args = (grant_id, 0u32, false).into_val(&f.env);
    mock_wrong_auth(
        &f.env,
        &intruder,
        &f.escrow.address,
        "resolve_dispute",
        resolve_args,
    );
    assert!(f.escrow.try_resolve_dispute(&grant_id, &0, &false).is_err());

    let limit_args = (5u32, 10u32).into_val(&f.env);
    mock_wrong_auth(
        &f.env,
        &intruder,
        &f.escrow.address,
        "set_grant_rate_limit",
        limit_args,
    );
    assert!(f.escrow.try_set_grant_rate_limit(&5, &10).is_err());

    assert_eq!(f.registry.admin(), f.registry_admin);
    assert_eq!(f.registry.pending_admin(), Some(incoming_admin));
    assert_eq!(
        f.registry.get_institution(&f.institution).status,
        InstitutionStatus::Verified
    );
    assert_eq!(
        f.registry.get_institution(&f.institution).payout,
        f.school_payout
    );
    assert_eq!(
        f.registry.get_institution(&f.institution).contact_hash,
        None
    );
    assert_eq!(
        f.registry.get_institution(&f.institution).contact_channel,
        None
    );
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Disputed
    );
    let rate_limit = f.escrow.get_grant_rate_limit();
    assert_eq!(rate_limit.max_grants, 10);
    assert_eq!(rate_limit.window_ledgers, 17_280);
    assert_eq!(rate_limit.generation, 0);
    assert_eq!(f.escrow.get_config().admin, f.escrow_admin);
}
