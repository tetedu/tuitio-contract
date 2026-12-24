mod common;

use common::*;
use soroban_sdk::{
    testutils::{Address as _, Events as _},
    xdr::{ContractEventBody, ScVal},
    Address,
};
use tuition_escrow::{EscrowError, GrantStatus, AMENDMENT_TTL};

fn propose(
    f: &Fixture,
    proposer: &Address,
    grant_id: u64,
    amount: Option<i128>,
    terms: Option<u32>,
    window: Option<u64>,
    expires: Option<u64>,
) -> u64 {
    f.escrow
        .propose_amendment(proposer, &grant_id, &amount, &terms, &window, &expires)
}

fn emitted_names(f: &Fixture) -> std::vec::Vec<std::string::String> {
    let events = f.env.events().all().filter_by_contract(&f.escrow.address);
    events
        .events()
        .iter()
        .map(|event| {
            let ContractEventBody::V0(body) = &event.body;
            match body.topics.first() {
                Some(ScVal::Symbol(symbol)) => {
                    std::string::String::from_utf8(symbol.0.as_vec().clone()).unwrap()
                }
                _ => std::string::String::new(),
            }
        })
        .collect()
}

#[test]
fn increasing_the_amount_pulls_the_delta_into_escrow() {
    let f = setup();
    let grant_id = f.create();
    let after_funding = f.token.balance(&f.sponsor);

    let id = propose(&f, &f.sponsor, grant_id, Some(60_0000000), None, None, None);
    f.escrow.approve_amendment(&f.institution, &id);
    f.escrow.execute_amendment(&id);

    let grant = f.escrow.get_grant(&grant_id);
    assert_eq!(grant.term_amount, 60_0000000);
    assert_eq!(grant.terms_total, TERMS);
    assert_eq!(
        f.escrow.locked_amount(&grant_id),
        60_0000000 * i128::from(TERMS)
    );
    assert_eq!(
        f.escrow.total_locked_value(),
        60_0000000 * i128::from(TERMS)
    );
    assert_eq!(
        f.token.balance(&f.escrow.address),
        60_0000000 * i128::from(TERMS)
    );
    assert_eq!(f.token.balance(&f.sponsor), after_funding - 40_0000000);
}

#[test]
fn decreasing_the_amount_refunds_the_sponsor() {
    let f = setup();
    let grant_id = f.create();
    let after_funding = f.token.balance(&f.sponsor);

    let id = propose(&f, &f.sponsor, grant_id, Some(40_0000000), None, None, None);
    f.escrow.approve_amendment(&f.institution, &id);
    f.escrow.execute_amendment(&id);

    assert_eq!(f.escrow.get_grant(&grant_id).term_amount, 40_0000000);
    assert_eq!(f.token.balance(&f.sponsor), after_funding + 40_0000000);
    assert_eq!(
        f.token.balance(&f.escrow.address),
        40_0000000 * i128::from(TERMS)
    );
    assert_eq!(
        f.escrow.locked_amount(&grant_id),
        40_0000000 * i128::from(TERMS)
    );
}

#[test]
fn adding_terms_requires_and_pulls_additional_funding() {
    let f = setup();
    let grant_id = f.create();
    let after_funding = f.token.balance(&f.sponsor);

    let id = propose(
        &f,
        &f.institution,
        grant_id,
        None,
        Some(TERMS + 1),
        None,
        None,
    );
    f.escrow.approve_amendment(&f.sponsor, &id);
    f.escrow.execute_amendment(&id);

    assert_eq!(f.escrow.get_grant(&grant_id).terms_total, TERMS + 1);
    assert_eq!(f.token.balance(&f.sponsor), after_funding - TERM_AMOUNT);
    assert_eq!(
        f.escrow.locked_amount(&grant_id),
        TERM_AMOUNT * i128::from(TERMS + 1)
    );
}

#[test]
fn removing_terms_refunds_the_unused_commitment() {
    let f = setup();
    let grant_id = f.create();
    let after_funding = f.token.balance(&f.sponsor);

    let id = propose(&f, &f.sponsor, grant_id, None, Some(2), None, None);
    f.escrow.approve_amendment(&f.institution, &id);
    f.escrow.execute_amendment(&id);

    assert_eq!(f.escrow.get_grant(&grant_id).terms_total, 2);
    assert_eq!(f.token.balance(&f.sponsor), after_funding + TERM_AMOUNT * 2);
    assert_eq!(f.escrow.locked_amount(&grant_id), TERM_AMOUNT * 2);
}

#[test]
fn amendments_account_for_already_settled_terms() {
    let f = setup();
    let grant_id = f.create();
    f.attest_and_wait(grant_id, 0);
    f.escrow.release_term(&grant_id, &0);
    let after_release = f.token.balance(&f.sponsor);

    let id = propose(&f, &f.sponsor, grant_id, None, Some(2), None, None);
    f.escrow.approve_amendment(&f.institution, &id);
    f.escrow.execute_amendment(&id);

    let grant = f.escrow.get_grant(&grant_id);
    assert_eq!(grant.next_term, 1);
    assert_eq!(grant.terms_total, 2);
    assert_eq!(f.escrow.locked_amount(&grant_id), TERM_AMOUNT);
    assert_eq!(f.token.balance(&f.sponsor), after_release + TERM_AMOUNT * 2);
    assert_eq!(f.token.balance(&f.escrow.address), TERM_AMOUNT);
}

#[test]
fn partial_approval_cannot_execute() {
    let f = setup();
    let grant_id = f.create();
    let id = propose(&f, &f.sponsor, grant_id, Some(60_0000000), None, None, None);

    assert_eq!(
        typed_err(f.escrow.try_execute_amendment(&id)),
        EscrowError::AmendmentNotApproved
    );
    assert_eq!(f.escrow.get_grant(&grant_id).term_amount, TERM_AMOUNT);
}

#[test]
fn duplicate_party_approvals_are_rejected() {
    let f = setup();
    let grant_id = f.create();
    let id = propose(&f, &f.sponsor, grant_id, Some(60_0000000), None, None, None);

    assert_eq!(
        typed_err(f.escrow.try_approve_amendment(&f.sponsor, &id)),
        EscrowError::AlreadyApprovedByParty
    );
    f.escrow.approve_amendment(&f.institution, &id);
    assert_eq!(
        typed_err(f.escrow.try_approve_amendment(&f.institution, &id)),
        EscrowError::AlreadyApprovedByParty
    );
}

#[test]
fn unauthorized_parties_cannot_propose_or_approve() {
    let f = setup();
    let grant_id = f.create();
    let outsider = Address::generate(&f.env);

    assert_eq!(
        typed_err(f.escrow.try_propose_amendment(
            &outsider,
            &grant_id,
            &Some(60_0000000),
            &None,
            &None,
            &None,
        )),
        EscrowError::NotGrantParty
    );

    let id = propose(&f, &f.sponsor, grant_id, Some(60_0000000), None, None, None);
    assert_eq!(
        typed_err(f.escrow.try_approve_amendment(&outsider, &id)),
        EscrowError::NotGrantParty
    );
}

#[test]
fn a_new_proposal_supersedes_the_pending_one() {
    let f = setup();
    let grant_id = f.create();
    let first = propose(&f, &f.sponsor, grant_id, Some(60_0000000), None, None, None);
    let second = propose(
        &f,
        &f.institution,
        grant_id,
        Some(70_0000000),
        None,
        None,
        None,
    );

    assert!(f.escrow.get_amendment(&first).superseded);
    assert_eq!(f.escrow.active_amendment(&grant_id), Some(second));
    assert_eq!(
        typed_err(f.escrow.try_execute_amendment(&first)),
        EscrowError::AmendmentSuperseded
    );

    f.escrow.approve_amendment(&f.sponsor, &second);
    f.escrow.execute_amendment(&second);
    assert_eq!(f.escrow.get_grant(&grant_id).term_amount, 70_0000000);
}

#[test]
fn invalid_terms_are_rejected() {
    let f = setup();
    let grant_id = f.create();
    f.advance(100);

    assert_eq!(
        typed_err(f.escrow.try_propose_amendment(
            &f.sponsor,
            &grant_id,
            &Some(0),
            &None,
            &None,
            &None,
        )),
        EscrowError::InvalidAmount
    );
    assert_eq!(
        typed_err(f.escrow.try_propose_amendment(
            &f.sponsor,
            &grant_id,
            &None,
            &Some(0),
            &None,
            &None,
        )),
        EscrowError::InvalidTermCount
    );
    assert_eq!(
        typed_err(f.escrow.try_propose_amendment(
            &f.sponsor,
            &grant_id,
            &None,
            &None,
            &Some(0),
            &None,
        )),
        EscrowError::InvalidDisputeWindow
    );
    assert_eq!(
        typed_err(f.escrow.try_propose_amendment(
            &f.sponsor,
            &grant_id,
            &None,
            &None,
            &None,
            &Some(50),
        )),
        EscrowError::InvalidExpiry
    );
}

#[test]
fn settled_terms_cannot_be_removed() {
    let f = setup();
    let grant_id = f.create();
    for term in 0..2 {
        f.attest_and_wait(grant_id, term);
        f.escrow.release_term(&grant_id, &term);
    }

    assert_eq!(
        typed_err(f.escrow.try_propose_amendment(
            &f.sponsor,
            &grant_id,
            &None,
            &Some(1),
            &None,
            &None,
        )),
        EscrowError::InvalidTermCount
    );
}

#[test]
fn amendments_are_refused_while_a_settlement_is_in_flight() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);
    assert_eq!(
        typed_err(f.escrow.try_propose_amendment(
            &f.sponsor,
            &grant_id,
            &Some(60_0000000),
            &None,
            &None,
            &None,
        )),
        EscrowError::SettlementInFlight
    );

    let disputed = f.create();
    f.dispute(disputed, 0);
    assert_eq!(
        typed_err(f.escrow.try_propose_amendment(
            &f.sponsor,
            &disputed,
            &Some(60_0000000),
            &None,
            &None,
            &None,
        )),
        EscrowError::SettlementInFlight
    );
}

#[test]
fn inactive_grants_cannot_be_amended() {
    let completed = setup();
    let grant_id = completed.create_with(TERM_AMOUNT, 1);
    completed.attest_and_wait(grant_id, 0);
    completed.escrow.release_term(&grant_id, &0);
    assert_eq!(
        completed.escrow.get_grant(&grant_id).status,
        GrantStatus::Completed
    );
    assert_eq!(
        typed_err(completed.escrow.try_propose_amendment(
            &completed.sponsor,
            &grant_id,
            &Some(60_0000000),
            &None,
            &None,
            &None,
        )),
        EscrowError::GrantNotActive
    );

    let cancelled = setup();
    let cancelled_id = cancelled.create();
    cancelled.escrow.cancel_grant(&cancelled_id);
    assert_eq!(
        typed_err(cancelled.escrow.try_propose_amendment(
            &cancelled.sponsor,
            &cancelled_id,
            &Some(60_0000000),
            &None,
            &None,
            &None,
        )),
        EscrowError::GrantNotActive
    );
}

#[test]
fn unamended_terms_are_preserved() {
    let f = setup();
    let grant_id = f.create();

    let id = propose(&f, &f.sponsor, grant_id, Some(60_0000000), None, None, None);
    f.escrow.approve_amendment(&f.institution, &id);
    f.escrow.execute_amendment(&id);

    let grant = f.escrow.get_grant(&grant_id);
    assert_eq!(grant.terms_total, TERMS);
    assert_eq!(grant.next_term, 0);
    let settings = f.escrow.get_grant_settings(&grant_id);
    assert_eq!(settings.dispute_window, WINDOW);
    assert_eq!(settings.expires_at, 0);
}

#[test]
fn an_amendment_can_close_a_grant_and_refund_the_remainder() {
    let f = setup();
    let grant_id = f.create();
    f.attest_and_wait(grant_id, 0);
    f.escrow.release_term(&grant_id, &0);
    let after_release = f.token.balance(&f.sponsor);

    let id = propose(&f, &f.sponsor, grant_id, None, Some(1), None, None);
    f.escrow.approve_amendment(&f.institution, &id);
    f.escrow.execute_amendment(&id);

    let grant = f.escrow.get_grant(&grant_id);
    assert_eq!(grant.status, GrantStatus::Completed);
    assert_eq!(grant.next_term, 1);
    assert_eq!(f.escrow.locked_amount(&grant_id), 0);
    assert_eq!(f.escrow.active_grant_count(), 0);
    assert_eq!(f.token.balance(&f.sponsor), after_release + TERM_AMOUNT * 3);
    assert_eq!(f.token.balance(&f.escrow.address), 0);
    assert_eq!(f.escrow.total_refunded_value(), TERM_AMOUNT * 3);
}

#[test]
fn cancelling_an_amendment_blocks_execution() {
    let f = setup();
    let grant_id = f.create();
    let id = propose(&f, &f.sponsor, grant_id, Some(60_0000000), None, None, None);
    f.escrow.approve_amendment(&f.institution, &id);
    f.escrow.cancel_amendment(&f.institution, &id);

    assert_eq!(
        typed_err(f.escrow.try_execute_amendment(&id)),
        EscrowError::AmendmentCancelled
    );
}

#[test]
fn expired_amendments_cannot_execute() {
    let f = setup();
    let grant_id = f.create();
    let id = propose(&f, &f.sponsor, grant_id, Some(60_0000000), None, None, None);
    f.escrow.approve_amendment(&f.institution, &id);
    f.advance(AMENDMENT_TTL + 1);

    assert_eq!(
        typed_err(f.escrow.try_execute_amendment(&id)),
        EscrowError::AmendmentExpired
    );
}

#[test]
fn execution_emits_before_and_after_values() {
    let f = setup();
    let grant_id = f.create();
    let id = propose(
        &f,
        &f.sponsor,
        grant_id,
        Some(60_0000000),
        None,
        Some(3600),
        None,
    );
    f.escrow.approve_amendment(&f.institution, &id);
    f.escrow.execute_amendment(&id);

    let names = emitted_names(&f);
    assert!(names.iter().any(|name| name == "amendment_executed"));
    let amendment = f.escrow.get_amendment(&id);
    assert_eq!(amendment.old_term_amount, TERM_AMOUNT);
    assert_eq!(amendment.new_term_amount, 60_0000000);
    assert_eq!(amendment.old_dispute_window, WINDOW);
    assert_eq!(amendment.new_dispute_window, 3600);
}
