mod common;

use common::*;
use soroban_sdk::{testutils::Address as _, Address};
use tuition_escrow::{EscrowError, Operation, TermStatus};

fn sum_locked(f: &Fixture) -> i128 {
    let mut total = 0i128;
    let mut id = 0u64;
    let next = f.escrow.next_grant_id();
    while id < next {
        total += f.escrow.locked_amount(&id);
        id += 1;
    }
    total
}

#[test]
fn tier3_multisig_resolution_is_blocked_by_the_circuit_breaker() {
    let f = setup_multisig(2);
    f.configure_tiers(None, false, i128::MAX);
    let grant_id = f.create();
    f.dispute(grant_id, 0);
    f.advance(TIER1);
    f.escrow.escalate_to_admin(&f.sponsor, &grant_id, &0);

    let first = f.signers.get(0).unwrap();
    let second = f.signers.get(1).unwrap();
    let proposal = f
        .escrow
        .propose_operation(&first, &Operation::ResolveDispute(grant_id, 0, true));
    f.escrow.approve_operation(&second, &proposal);

    f.propose_and_execute(Operation::Pause);
    assert_eq!(
        typed_err(f.escrow.try_execute_operation(&second, &proposal)),
        EscrowError::ContractPaused
    );
    assert!(!f.escrow.get_proposal(&proposal).executed);

    f.propose_and_execute(Operation::Unpause);
    f.escrow.execute_operation(&second, &proposal);

    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Released
    );
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
    assert_eq!(f.escrow.total_released_value(), TERM_AMOUNT);
    assert_eq!(f.escrow.total_locked_value(), TERM_AMOUNT * 3);
}

#[test]
fn an_amended_dispute_window_governs_new_attestations() {
    let f = setup();
    let grant_id = f.create();
    let id = f
        .escrow
        .propose_amendment(&f.sponsor, &grant_id, &None, &None, &Some(100), &None);
    f.escrow.approve_amendment(&f.institution, &id);
    f.escrow.execute_amendment(&id);

    assert_eq!(f.escrow.get_grant_settings(&grant_id).dispute_window, 100);

    f.escrow.attest_term(&grant_id, &0, &None);
    let term = f.escrow.get_term(&grant_id, &0);
    assert_eq!(term.release_after, term.attested_at + 100);

    f.advance(100);
    f.escrow.release_term(&grant_id, &0);
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
    assert_eq!(f.escrow.total_released_value(), TERM_AMOUNT);
}

#[test]
fn an_amended_amount_flows_through_mediator_resolution() {
    let f = setup_multisig(2);
    f.configure_tiers(Some(f.mediator.clone()), false, i128::MAX);
    let grant_id = f.create();

    let amendment = f.escrow.propose_amendment(
        &f.sponsor,
        &grant_id,
        &Some(60_0000000),
        &None,
        &None,
        &None,
    );
    f.escrow.approve_amendment(&f.institution, &amendment);
    f.escrow.execute_amendment(&amendment);
    assert_eq!(
        f.escrow.total_locked_value(),
        60_0000000 * i128::from(TERMS)
    );

    f.dispute(grant_id, 0);
    f.advance(TIER1);
    f.escrow.escalate_to_mediator(&f.institution, &grant_id, &0);
    f.escrow.resolve_tier2(&f.mediator, &grant_id, &0, &true);

    assert_eq!(f.token.balance(&f.school_payout), 60_0000000);
    assert_eq!(f.escrow.total_released_value(), 60_0000000);
    assert_eq!(f.escrow.total_locked_value(), 60_0000000 * 3);
}

#[test]
fn a_signer_change_invalidates_a_pending_tier3_proposal() {
    let f = setup_multisig(2);
    f.configure_tiers(None, false, i128::MAX);
    let grant_id = f.create();
    f.dispute(grant_id, 0);
    f.advance(TIER1);
    f.escrow.escalate_to_admin(&f.sponsor, &grant_id, &0);

    let first = f.signers.get(0).unwrap();
    let second = f.signers.get(1).unwrap();
    let stale = f
        .escrow
        .propose_operation(&first, &Operation::ResolveDispute(grant_id, 0, true));
    f.escrow.approve_operation(&second, &stale);

    let new_signer = Address::generate(&f.env);
    f.propose_and_execute(Operation::AddSigner(new_signer));

    assert_eq!(
        typed_err(f.escrow.try_execute_operation(&second, &stale)),
        EscrowError::ProposalStale
    );

    let fresh = f
        .escrow
        .propose_operation(&first, &Operation::ResolveDispute(grant_id, 0, true));
    f.escrow.approve_operation(&second, &fresh);
    f.escrow.execute_operation(&second, &fresh);
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Released
    );
}

#[test]
fn amendments_pause_and_resume_with_the_circuit_breaker() {
    let f = setup_multisig(2);
    let grant_id = f.create();
    f.propose_and_execute(Operation::Pause);

    assert_eq!(
        typed_err(f.escrow.try_propose_amendment(
            &f.sponsor,
            &grant_id,
            &Some(60_0000000),
            &None,
            &None,
            &None,
        )),
        EscrowError::ContractPaused
    );

    f.propose_and_execute(Operation::Unpause);
    let id = f.escrow.propose_amendment(
        &f.sponsor,
        &grant_id,
        &Some(60_0000000),
        &None,
        &None,
        &None,
    );
    f.escrow.approve_amendment(&f.institution, &id);
    f.escrow.execute_amendment(&id);
    assert_eq!(f.escrow.get_grant(&grant_id).term_amount, 60_0000000);
    assert_eq!(
        f.escrow.total_locked_value(),
        60_0000000 * i128::from(TERMS)
    );
}

#[test]
fn analytics_reconcile_across_release_refund_cancel_and_amendment() {
    let f = setup();
    let released = f.create();
    let refunded = f.create_with(TERM_AMOUNT, 2);
    let cancelled = f.create();
    let amended = f.create();

    f.attest_and_wait(released, 0);
    f.escrow.release_term(&released, &0);

    f.dispute(refunded, 0);
    f.escrow.resolve_dispute(&refunded, &0, &false);

    f.escrow.cancel_grant(&cancelled);

    let id =
        f.escrow
            .propose_amendment(&f.sponsor, &amended, &Some(60_0000000), &None, &None, &None);
    f.escrow.approve_amendment(&f.institution, &id);
    f.escrow.execute_amendment(&id);

    assert_eq!(f.escrow.total_locked_value(), sum_locked(&f));
    assert_eq!(
        f.escrow.total_locked_value(),
        TERM_AMOUNT * 3 + TERM_AMOUNT + 60_0000000 * 4
    );
    assert_eq!(f.escrow.total_released_value(), TERM_AMOUNT);
    assert_eq!(
        f.escrow.total_refunded_value(),
        TERM_AMOUNT + TERM_AMOUNT * 4
    );
    assert_eq!(f.escrow.active_grant_count(), 3);
    assert_eq!(f.token.balance(&f.escrow.address), sum_locked(&f));
}
