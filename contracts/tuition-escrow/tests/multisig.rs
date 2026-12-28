mod common;

use common::*;
use soroban_sdk::{testutils::Address as _, vec, Address, Env};
use tuition_escrow::{
    DataKey, EscrowError, Operation, TuitionEscrow, TuitionEscrowClient, DEFAULT_PROPOSAL_TTL,
};

fn raw_client(env: &Env) -> TuitionEscrowClient<'static> {
    let id = env.register(TuitionEscrow, ());
    TuitionEscrowClient::new(env, &id)
}

#[test]
fn initialization_rejects_invalid_signer_sets_and_thresholds() {
    let env = Env::default();
    let registry = Address::generate(&env);
    let escrow = raw_client(&env);

    let empty: soroban_sdk::Vec<Address> = vec![&env];
    assert_eq!(
        typed_err(escrow.try_initialize_multisig(&registry, &WINDOW, &empty, &1)),
        EscrowError::InvalidSignerSet
    );

    let two = vec![&env, Address::generate(&env), Address::generate(&env)];
    assert_eq!(
        typed_err(escrow.try_initialize_multisig(&registry, &WINDOW, &two, &0)),
        EscrowError::InvalidThreshold
    );
    assert_eq!(
        typed_err(escrow.try_initialize_multisig(&registry, &WINDOW, &two, &3)),
        EscrowError::InvalidThreshold
    );

    let duplicate = vec![&env, two.get(0).unwrap(), two.get(0).unwrap()];
    assert_eq!(
        typed_err(escrow.try_initialize_multisig(&registry, &WINDOW, &duplicate, &1)),
        EscrowError::InvalidSignerSet
    );
}

#[test]
fn legacy_initialize_and_multisig_initialize_are_mutually_exclusive() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let registry = Address::generate(&env);
    let escrow = raw_client(&env);
    escrow.initialize(&admin, &registry, &WINDOW);

    let config = escrow.get_multisig_config();
    assert_eq!(config.threshold, 1);
    assert_eq!(config.signers.len(), 1);
    assert_eq!(config.signers.get(0).unwrap(), admin);
    assert_eq!(escrow.get_config().admin, admin);

    let two = vec![&env, Address::generate(&env), Address::generate(&env)];
    assert_eq!(
        typed_err(escrow.try_initialize_multisig(&registry, &WINDOW, &two, &1)),
        EscrowError::AlreadyInitialized
    );
}

#[test]
fn only_authorized_signers_can_propose_approve_or_execute() {
    let f = setup_multisig(2);
    let outsider = Address::generate(&f.env);
    let signer = f.signers.get(0).unwrap();

    assert_eq!(
        typed_err(f.escrow.try_propose_operation(&outsider, &Operation::Pause)),
        EscrowError::NotASigner
    );

    let id = f.escrow.propose_operation(&signer, &Operation::Pause);
    assert_eq!(
        typed_err(f.escrow.try_approve_operation(&outsider, &id)),
        EscrowError::NotASigner
    );
    assert_eq!(
        typed_err(f.escrow.try_execute_operation(&outsider, &id)),
        EscrowError::NotASigner
    );
}

#[test]
fn duplicate_approvals_are_rejected() {
    let f = setup_multisig(2);
    let signer = f.signers.get(0).unwrap();
    let id = f.escrow.propose_operation(&signer, &Operation::Pause);

    assert_eq!(
        typed_err(f.escrow.try_approve_operation(&signer, &id)),
        EscrowError::AlreadyApproved
    );
}

#[test]
fn execution_before_the_threshold_is_rejected() {
    let f = setup_multisig(2);
    let signer = f.signers.get(0).unwrap();
    let id = f.escrow.propose_operation(&signer, &Operation::Pause);

    assert_eq!(
        typed_err(f.escrow.try_execute_operation(&signer, &id)),
        EscrowError::ThresholdNotMet
    );
    assert!(!f.escrow.is_paused());
}

#[test]
fn pause_and_unpause_require_the_full_threshold() {
    let f = setup_multisig(2);
    let first = f.signers.get(0).unwrap();
    let second = f.signers.get(1).unwrap();

    let pause = f.escrow.propose_operation(&first, &Operation::Pause);
    f.escrow.approve_operation(&second, &pause);
    f.escrow.execute_operation(&second, &pause);
    assert!(f.escrow.is_paused());

    let unpause = f.escrow.propose_operation(&first, &Operation::Unpause);
    f.escrow.approve_operation(&second, &unpause);
    f.escrow.execute_operation(&second, &unpause);
    assert!(!f.escrow.is_paused());
}

#[test]
fn circuit_breaker_blocks_financial_and_amendment_operations() {
    let f = setup_multisig(2);
    let grant_id = f.create();
    f.propose_and_execute(Operation::Pause);

    assert_eq!(
        typed_err(f.escrow.try_create_grant(
            &f.sponsor,
            &f.beneficiary,
            &f.institution,
            &f.token.address,
            &TERM_AMOUNT,
            &TERMS,
            &None,
        )),
        EscrowError::ContractPaused
    );
    assert_eq!(
        typed_err(f.escrow.try_attest_term(&grant_id, &0, &None)),
        EscrowError::ContractPaused
    );
    assert_eq!(
        typed_err(f.escrow.try_propose_amendment(
            &f.sponsor,
            &grant_id,
            &Some(TERM_AMOUNT + 1),
            &None,
            &None,
            &None,
        )),
        EscrowError::ContractPaused
    );

    f.propose_and_execute(Operation::Unpause);
    f.escrow.attest_term(&grant_id, &0, &None);
}

#[test]
fn cancellation_prevents_later_execution_and_replay_is_blocked() {
    let f = setup_multisig(2);
    let first = f.signers.get(0).unwrap();
    let second = f.signers.get(1).unwrap();

    let cancelled = f.escrow.propose_operation(&first, &Operation::Pause);
    f.escrow.approve_operation(&second, &cancelled);
    f.escrow.cancel_operation(&second, &cancelled);
    assert_eq!(
        typed_err(f.escrow.try_execute_operation(&second, &cancelled)),
        EscrowError::ProposalCancelled
    );
    assert_eq!(
        typed_err(f.escrow.try_approve_operation(&second, &cancelled)),
        EscrowError::ProposalCancelled
    );

    let executed = f.escrow.propose_operation(&first, &Operation::Pause);
    f.escrow.approve_operation(&second, &executed);
    f.escrow.execute_operation(&second, &executed);
    assert_eq!(
        typed_err(f.escrow.try_execute_operation(&second, &executed)),
        EscrowError::ProposalAlreadyExecuted
    );
    assert_eq!(
        typed_err(f.escrow.try_approve_operation(&second, &executed)),
        EscrowError::ProposalAlreadyExecuted
    );
}

#[test]
fn proposals_expire_after_their_ttl() {
    let f = setup_multisig(2);
    let first = f.signers.get(0).unwrap();
    let second = f.signers.get(1).unwrap();
    let id = f.escrow.propose_operation(&first, &Operation::Pause);
    f.escrow.approve_operation(&second, &id);

    f.advance(DEFAULT_PROPOSAL_TTL + 1);
    assert_eq!(
        typed_err(f.escrow.try_execute_operation(&second, &id)),
        EscrowError::ProposalExpired
    );
}

#[test]
fn signer_changes_advance_the_epoch_and_invalidate_pending_proposals() {
    let f = setup_multisig(2);
    let first = f.signers.get(0).unwrap();
    let second = f.signers.get(1).unwrap();
    let new_signer = Address::generate(&f.env);

    let pending = f.escrow.propose_operation(&first, &Operation::Pause);
    f.escrow.approve_operation(&second, &pending);

    let add = f
        .escrow
        .propose_operation(&first, &Operation::AddSigner(new_signer.clone()));
    f.escrow.approve_operation(&second, &add);
    f.escrow.execute_operation(&second, &add);

    assert_eq!(f.escrow.signers().len(), 4);
    assert!(f.escrow.is_signer(&new_signer));
    assert_eq!(f.escrow.get_multisig_config().epoch, 2);
    assert_eq!(
        typed_err(f.escrow.try_execute_operation(&second, &pending)),
        EscrowError::ProposalStale
    );
}

#[test]
fn duplicate_signer_addition_is_rejected() {
    let f = setup_multisig(2);
    let first = f.signers.get(0).unwrap();
    let second = f.signers.get(1).unwrap();
    let id = f
        .escrow
        .propose_operation(&first, &Operation::AddSigner(first.clone()));
    f.escrow.approve_operation(&second, &id);
    assert_eq!(
        typed_err(f.escrow.try_execute_operation(&second, &id)),
        EscrowError::DuplicateSigner
    );
}

#[test]
fn removing_a_signer_cannot_leave_the_threshold_unreachable() {
    let f = setup_multisig(3);
    let first = f.signers.get(0).unwrap();
    let second = f.signers.get(1).unwrap();
    let third = f.signers.get(2).unwrap();
    let id = f
        .escrow
        .propose_operation(&first, &Operation::RemoveSigner(third.clone()));
    f.escrow.approve_operation(&second, &id);
    f.escrow.approve_operation(&third, &id);
    assert_eq!(
        typed_err(f.escrow.try_execute_operation(&second, &id)),
        EscrowError::InvalidThreshold
    );
    assert!(f.escrow.is_signer(&third));
}

#[test]
fn the_last_signer_cannot_be_removed() {
    let f = setup();
    let signer = f.signers.get(0).unwrap();
    let id = f
        .escrow
        .propose_operation(&signer, &Operation::RemoveSigner(signer.clone()));
    assert_eq!(
        typed_err(f.escrow.try_execute_operation(&signer, &id)),
        EscrowError::InvalidSignerSet
    );
}

#[test]
fn a_single_signer_cannot_lower_the_threshold() {
    let f = setup_multisig(2);
    let first = f.signers.get(0).unwrap();
    let second = f.signers.get(1).unwrap();
    let id = f
        .escrow
        .propose_operation(&first, &Operation::SetThreshold(1));
    assert_eq!(
        typed_err(f.escrow.try_execute_operation(&first, &id)),
        EscrowError::ThresholdNotMet
    );
    f.escrow.approve_operation(&second, &id);
    f.escrow.execute_operation(&second, &id);
    assert_eq!(f.escrow.threshold(), 1);
    assert_eq!(f.escrow.get_multisig_config().epoch, 2);
}

#[test]
fn a_legacy_deployment_falls_back_to_the_single_admin_signer() {
    let f = setup();
    f.env.as_contract(&f.escrow.address, || {
        f.env.storage().instance().remove(&DataKey::MultiSigConfig);
    });

    let admin = f.signers.first().unwrap();
    assert_eq!(f.escrow.threshold(), 1);
    assert_eq!(f.escrow.signers().len(), 1);
    assert_eq!(f.escrow.signers().first().unwrap(), admin);
    assert!(f.escrow.is_signer(&admin));

    let id = f.escrow.propose_operation(&admin, &Operation::Pause);
    f.escrow.execute_operation(&admin, &id);
    assert!(f.escrow.is_paused());

    let unpause = f.escrow.propose_operation(&admin, &Operation::Unpause);
    f.escrow.execute_operation(&admin, &unpause);
    assert!(!f.escrow.is_paused());
}

#[test]
fn threshold_updates_are_bounded_by_the_signer_count() {
    let f = setup_multisig(2);
    let first = f.signers.get(0).unwrap();
    let second = f.signers.get(1).unwrap();
    let id = f
        .escrow
        .propose_operation(&first, &Operation::SetThreshold(4));
    f.escrow.approve_operation(&second, &id);
    assert_eq!(
        typed_err(f.escrow.try_execute_operation(&second, &id)),
        EscrowError::InvalidThreshold
    );
}
