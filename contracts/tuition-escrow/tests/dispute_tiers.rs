mod common;

use common::*;
use soroban_sdk::{
    testutils::{Address as _, Events as _},
    xdr::{ContractEventBody, ScVal},
    Address,
};
use tuition_escrow::{DataKey, DisputeTier, EscrowError, TermStatus};

fn typed_err<T, E>(
    result: Result<Result<T, E>, Result<EscrowError, soroban_sdk::InvokeError>>,
) -> EscrowError {
    result
        .err()
        .expect("call should fail")
        .expect("typed error")
}

#[test]
fn tier1_refunds_automatically_after_its_deadline() {
    let f = setup();
    f.configure_tiers(None, false, i128::MAX);
    let grant_id = f.create();
    f.dispute(grant_id, 0);

    assert_eq!(
        typed_err(f.escrow.try_resolve_tier1(&grant_id, &0)),
        EscrowError::TierDeadlineNotReached
    );

    let sponsor_before = f.token.balance(&f.sponsor);
    f.advance(TIER1);
    f.escrow.resolve_tier1(&grant_id, &0);

    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Refunded
    );
    assert_eq!(f.token.balance(&f.sponsor), sponsor_before + TERM_AMOUNT);
    assert_eq!(f.token.balance(&f.school_payout), 0);
    assert_eq!(f.escrow.total_refunded_value(), TERM_AMOUNT);
    assert_eq!(f.escrow.get_grant(&grant_id).next_term, 1);
}

#[test]
fn tier1_can_release_when_configured() {
    let f = setup();
    f.configure_tiers(None, true, i128::MAX);
    let grant_id = f.create();
    f.dispute(grant_id, 0);
    f.advance(TIER1);

    f.escrow.resolve_tier1(&grant_id, &0);

    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Released
    );
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
    assert_eq!(f.escrow.total_released_value(), TERM_AMOUNT);
}

#[test]
fn tier1_refuses_to_bypass_review_above_the_automatic_ceiling() {
    let f = setup();
    f.configure_tiers(None, false, TERM_AMOUNT - 1);
    let grant_id = f.create();
    f.dispute(grant_id, 0);
    f.advance(TIER1);

    assert_eq!(
        typed_err(f.escrow.try_resolve_tier1(&grant_id, &0)),
        EscrowError::Tier1RequiresReview
    );
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Disputed
    );
}

#[test]
fn tier1_release_requires_a_payable_institution() {
    let f = setup();
    f.configure_tiers(None, true, i128::MAX);
    let grant_id = f.create();
    f.dispute(grant_id, 0);
    f.registry.suspend(&f.institution);
    f.advance(TIER1);

    assert_eq!(
        typed_err(f.escrow.try_resolve_tier1(&grant_id, &0)),
        EscrowError::Tier1RequiresReview
    );
}

#[test]
fn mediator_escalation_requires_deadline_and_configured_mediator() {
    let f = setup();
    f.configure_tiers(None, false, i128::MAX);
    let grant_id = f.create();
    f.dispute(grant_id, 0);

    assert_eq!(
        typed_err(f.escrow.try_escalate_to_mediator(&f.sponsor, &grant_id, &0)),
        EscrowError::TierDeadlineNotReached
    );

    f.advance(TIER1);
    assert_eq!(
        typed_err(f.escrow.try_escalate_to_mediator(&f.sponsor, &grant_id, &0)),
        EscrowError::NoMediatorConfigured
    );
}

#[test]
fn tier2_mediator_resolves_and_only_the_assigned_mediator_may_do_so() {
    let f = setup();
    f.configure_tiers(Some(f.mediator.clone()), false, i128::MAX);
    let grant_id = f.create();
    f.dispute(grant_id, 0);
    f.advance(TIER1);

    f.escrow.escalate_to_mediator(&f.sponsor, &grant_id, &0);
    let dispute = f.escrow.get_dispute(&grant_id, &0);
    assert_eq!(dispute.tier, DisputeTier::Tier2);
    assert_eq!(dispute.mediator, Some(f.mediator.clone()));

    let impostor = Address::generate(&f.env);
    assert_eq!(
        typed_err(f.escrow.try_resolve_tier2(&impostor, &grant_id, &0, &true)),
        EscrowError::NotMediator
    );

    f.escrow.resolve_tier2(&f.mediator, &grant_id, &0, &true);
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Released
    );
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
}

#[test]
fn expired_tier2_deadline_requires_escalation() {
    let f = setup();
    f.configure_tiers(Some(f.mediator.clone()), false, i128::MAX);
    let grant_id = f.create();
    f.dispute(grant_id, 0);
    f.advance(TIER1);
    f.escrow.escalate_to_mediator(&f.sponsor, &grant_id, &0);

    f.advance(TIER2);
    assert_eq!(
        typed_err(
            f.escrow
                .try_resolve_tier2(&f.mediator, &grant_id, &0, &false)
        ),
        EscrowError::TierDeadlineExpired
    );

    f.escrow.escalate_to_admin(&f.mediator, &grant_id, &0);
    assert_eq!(f.escrow.get_dispute(&grant_id, &0).tier, DisputeTier::Tier3);
}

#[test]
fn tier3_resolution_requires_the_multisig_threshold() {
    let f = setup_multisig(2);
    f.configure_tiers(None, false, i128::MAX);
    let grant_id = f.create();
    f.dispute(grant_id, 0);
    f.advance(TIER1);
    f.escrow.escalate_to_admin(&f.sponsor, &grant_id, &0);

    let proposer = f.signers.first().unwrap();
    let approver = f.signers.get(1).unwrap();
    let outsider = Address::generate(&f.env);
    let proposal_id = f.escrow.propose_operation(
        &proposer,
        &tuition_escrow::Operation::ResolveDispute(grant_id, 0, true),
    );

    assert_eq!(
        typed_err(f.escrow.try_approve_operation(&proposer, &proposal_id)),
        EscrowError::AlreadyApproved
    );
    assert_eq!(
        typed_err(f.escrow.try_execute_operation(&outsider, &proposal_id)),
        EscrowError::NotASigner
    );
    assert_eq!(
        typed_err(f.escrow.try_execute_operation(&proposer, &proposal_id)),
        EscrowError::ThresholdNotMet
    );

    f.escrow.approve_operation(&approver, &proposal_id);
    f.escrow.execute_operation(&approver, &proposal_id);

    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Released
    );
    assert_eq!(f.token.balance(&f.school_payout), TERM_AMOUNT);
    assert!(f.escrow.get_proposal(&proposal_id).executed);
}

#[test]
fn tier3_default_refund_applies_after_the_final_deadline() {
    let f = setup();
    f.configure_tiers(None, false, i128::MAX);
    let grant_id = f.create();
    f.dispute(grant_id, 0);
    f.advance(TIER1);
    f.escrow.escalate_to_admin(&f.sponsor, &grant_id, &0);

    assert_eq!(
        typed_err(f.escrow.try_resolve_tier3_default(&grant_id, &0)),
        EscrowError::TierDeadlineNotReached
    );

    let sponsor_before = f.token.balance(&f.sponsor);
    f.advance(TIER3);
    f.escrow.resolve_tier3_default(&grant_id, &0);

    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Refunded
    );
    assert_eq!(f.token.balance(&f.sponsor), sponsor_before + TERM_AMOUNT);
    assert_eq!(f.escrow.get_dispute(&grant_id, &0).tier, DisputeTier::Tier3);
}

#[test]
fn tiers_only_move_forward_and_only_resolve_at_their_own_tier() {
    let f = setup();
    f.configure_tiers(Some(f.mediator.clone()), false, i128::MAX);
    let grant_id = f.create();
    f.dispute(grant_id, 0);
    f.advance(TIER1);

    assert_eq!(
        typed_err(
            f.escrow
                .try_resolve_tier2(&f.mediator, &grant_id, &0, &true)
        ),
        EscrowError::InvalidDisputeTier
    );
    assert_eq!(
        typed_err(f.escrow.try_resolve_tier3_default(&grant_id, &0)),
        EscrowError::InvalidDisputeTier
    );

    f.escrow.escalate_to_mediator(&f.sponsor, &grant_id, &0);
    assert_eq!(
        typed_err(f.escrow.try_escalate_to_mediator(&f.sponsor, &grant_id, &0)),
        EscrowError::InvalidDisputeTier
    );
    assert_eq!(
        typed_err(f.escrow.try_resolve_tier1(&grant_id, &0)),
        EscrowError::InvalidDisputeTier
    );

    f.advance(TIER2);
    f.escrow.escalate_to_admin(&f.sponsor, &grant_id, &0);
    assert_eq!(
        typed_err(f.escrow.try_escalate_to_admin(&f.sponsor, &grant_id, &0)),
        EscrowError::InvalidDisputeTier
    );
}

#[test]
fn tier3_escalation_from_tier1_requires_no_configured_mediator() {
    let f = setup();
    f.configure_tiers(Some(f.mediator.clone()), false, i128::MAX);
    let grant_id = f.create();
    f.dispute(grant_id, 0);
    f.advance(TIER1);

    assert_eq!(
        typed_err(f.escrow.try_escalate_to_admin(&f.sponsor, &grant_id, &0)),
        EscrowError::MediatorRequired
    );
}

#[test]
fn unauthorized_actors_cannot_escalate_or_resolve() {
    let f = setup();
    f.configure_tiers(None, false, i128::MAX);
    let grant_id = f.create();
    f.dispute(grant_id, 0);
    f.advance(TIER1);

    let outsider = Address::generate(&f.env);
    assert_eq!(
        typed_err(f.escrow.try_escalate_to_admin(&outsider, &grant_id, &0)),
        EscrowError::NotGrantParty
    );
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
fn a_legacy_deployment_uses_default_tier_timeouts() {
    let f = setup();
    f.env.as_contract(&f.escrow.address, || {
        f.env
            .storage()
            .instance()
            .remove(&DataKey::DisputeTierConfig);
    });

    let tiers = f.escrow.get_dispute_tiers();
    assert_eq!(tiers.tier1_timeout, 3 * 24 * 60 * 60);
    assert_eq!(tiers.tier2_timeout, 7 * 24 * 60 * 60);
    assert_eq!(tiers.tier3_timeout, 14 * 24 * 60 * 60);
    assert_eq!(tiers.mediator, None);

    let grant_id = f.create();
    f.dispute(grant_id, 0);
    f.advance(3 * 24 * 60 * 60);
    f.escrow.resolve_tier1(&grant_id, &0);
    assert_eq!(
        f.escrow.get_term(&grant_id, &0).status,
        TermStatus::Refunded
    );
}

#[test]
fn legacy_resolution_cannot_bypass_escalated_tiers() {
    let f = setup();
    f.configure_tiers(Some(f.mediator.clone()), false, i128::MAX);
    let grant_id = f.create();
    f.dispute(grant_id, 0);
    f.advance(TIER1);
    f.escrow.escalate_to_mediator(&f.sponsor, &grant_id, &0);

    assert_eq!(
        typed_err(f.escrow.try_resolve_dispute(&grant_id, &0, &true)),
        EscrowError::InvalidDisputeTier
    );
}

#[test]
fn escalation_and_tier_resolution_emit_events() {
    let f = setup();
    f.configure_tiers(Some(f.mediator.clone()), false, i128::MAX);
    let grant_id = f.create();
    f.dispute(grant_id, 0);
    f.advance(TIER1);

    f.escrow.escalate_to_mediator(&f.sponsor, &grant_id, &0);
    let names = emitted_names(&f);
    assert!(names.iter().any(|name| name == "dispute_escalated"));

    f.escrow.resolve_tier2(&f.mediator, &grant_id, &0, &false);
    let names = emitted_names(&f);
    assert!(names.iter().any(|name| name == "dispute_tier_resolved"));
    assert!(names.iter().any(|name| name == "dispute_resolved"));
}
