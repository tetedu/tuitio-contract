mod common;

use common::*;
use tuition_escrow::{EscrowError, GrantStatus};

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
fn an_empty_contract_reports_zero_analytics() {
    let f = setup();
    assert_eq!(f.escrow.total_locked_value(), 0);
    assert_eq!(f.escrow.total_released_value(), 0);
    assert_eq!(f.escrow.total_refunded_value(), 0);
    assert_eq!(f.escrow.active_grant_count(), 0);
    assert_eq!(f.escrow.released_term_count(), 0);
    assert_eq!(f.escrow.average_time_to_release(), 0);
}

#[test]
fn creating_grants_updates_locked_value_and_active_count() {
    let f = setup();
    let first = f.create_with(TERM_AMOUNT, 2);
    let second = f.create_with(TERM_AMOUNT, TERMS);

    assert_eq!(
        f.escrow.total_locked_value(),
        TERM_AMOUNT * i128::from(2 + TERMS)
    );
    assert_eq!(f.escrow.active_grant_count(), 2);
    assert_eq!(f.escrow.locked_amount(&first), TERM_AMOUNT * 2);
    assert_eq!(
        f.escrow.locked_amount(&second),
        TERM_AMOUNT * i128::from(TERMS)
    );
    assert_eq!(f.escrow.total_released_value(), 0);
    assert_eq!(f.escrow.total_refunded_value(), 0);
}

#[test]
fn releases_track_value_velocity_and_completion() {
    let f = setup();
    let grant_id = f.create();

    f.attest_and_wait(grant_id, 0);
    f.escrow.release_term(&grant_id, &0);

    assert_eq!(f.escrow.total_locked_value(), TERM_AMOUNT * 3);
    assert_eq!(f.escrow.total_released_value(), TERM_AMOUNT);
    assert_eq!(f.escrow.released_term_count(), 1);
    assert_eq!(f.escrow.average_time_to_release(), WINDOW + 1);
    assert_eq!(f.escrow.active_grant_count(), 1);

    for term in 1..TERMS {
        f.attest_and_wait(grant_id, term);
        f.escrow.release_term(&grant_id, &term);
    }

    assert_eq!(f.escrow.total_locked_value(), 0);
    assert_eq!(
        f.escrow.total_released_value(),
        TERM_AMOUNT * i128::from(TERMS)
    );
    assert_eq!(f.escrow.released_term_count(), u64::from(TERMS));
    assert_eq!(f.escrow.average_time_to_release(), WINDOW + 1);
    assert_eq!(f.escrow.active_grant_count(), 0);
    assert_eq!(f.escrow.get_grant(&grant_id).status, GrantStatus::Completed);
}

#[test]
fn average_time_to_release_is_zero_until_a_term_settles() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.attest_term(&grant_id, &0, &None);

    assert_eq!(f.escrow.released_term_count(), 0);
    assert_eq!(f.escrow.average_time_to_release(), 0);
}

#[test]
fn refunds_reduce_locked_value_and_increase_refunded_value() {
    let f = setup();
    let grant_id = f.create();
    f.dispute(grant_id, 0);
    f.escrow.resolve_dispute(&grant_id, &0, &false);

    assert_eq!(f.escrow.total_locked_value(), TERM_AMOUNT * 3);
    assert_eq!(f.escrow.total_refunded_value(), TERM_AMOUNT);
    assert_eq!(f.escrow.total_released_value(), 0);
    assert_eq!(f.escrow.released_term_count(), 0);
    assert_eq!(f.escrow.average_time_to_release(), 0);
}

#[test]
fn cancellation_refunds_the_remainder_and_deactivates_the_grant() {
    let f = setup();
    let grant_id = f.create();
    f.attest_and_wait(grant_id, 0);
    f.escrow.release_term(&grant_id, &0);
    f.escrow.cancel_grant(&grant_id);

    assert_eq!(f.escrow.total_locked_value(), 0);
    assert_eq!(f.escrow.total_released_value(), TERM_AMOUNT);
    assert_eq!(f.escrow.total_refunded_value(), TERM_AMOUNT * 3);
    assert_eq!(f.escrow.active_grant_count(), 0);
    assert_eq!(f.escrow.locked_amount(&grant_id), 0);
}

#[test]
fn amendments_adjust_locked_value_without_touching_released_value() {
    let f = setup();
    let grant_id = f.create();

    let increase = f.escrow.propose_amendment(
        &f.sponsor,
        &grant_id,
        &Some(60_0000000),
        &None,
        &None,
        &None,
    );
    f.escrow.approve_amendment(&f.institution, &increase);
    f.escrow.execute_amendment(&increase);
    assert_eq!(
        f.escrow.total_locked_value(),
        60_0000000 * i128::from(TERMS)
    );
    assert_eq!(f.escrow.total_released_value(), 0);

    let decrease = f.escrow.propose_amendment(
        &f.institution,
        &grant_id,
        &Some(40_0000000),
        &None,
        &None,
        &None,
    );
    f.escrow.approve_amendment(&f.sponsor, &decrease);
    f.escrow.execute_amendment(&decrease);
    assert_eq!(
        f.escrow.total_locked_value(),
        40_0000000 * i128::from(TERMS)
    );
    assert_eq!(f.escrow.total_refunded_value(), 80_0000000);
}

#[test]
fn analytics_match_the_sum_of_per_grant_locked_amounts() {
    let f = setup();
    let released = f.create();
    let refunded = f.create();
    let cancelled = f.create();
    let untouched = f.create_with(TERM_AMOUNT, 2);

    f.attest_and_wait(released, 0);
    f.escrow.release_term(&released, &0);

    f.dispute(refunded, 0);
    f.escrow.resolve_dispute(&refunded, &0, &false);

    f.escrow.cancel_grant(&cancelled);

    assert_eq!(f.escrow.total_locked_value(), sum_locked(&f));
    assert_eq!(f.escrow.active_grant_count(), 3);
    assert_eq!(f.escrow.locked_amount(&untouched), TERM_AMOUNT * 2);
    assert_eq!(f.escrow.total_released_value(), TERM_AMOUNT);
    assert_eq!(f.escrow.total_refunded_value(), TERM_AMOUNT * 5);
}

#[test]
fn tiered_resolutions_feed_the_same_analytics() {
    let f = setup();
    f.configure_tiers(None, false, i128::MAX);
    let tier1 = f.create();
    f.dispute(tier1, 0);
    f.advance(TIER1);
    f.escrow.resolve_tier1(&tier1, &0);
    assert_eq!(f.escrow.total_refunded_value(), TERM_AMOUNT);

    f.configure_tiers(None, true, i128::MAX);
    let tier1_release = f.create();
    f.dispute(tier1_release, 0);
    f.advance(TIER1);
    f.escrow.resolve_tier1(&tier1_release, &0);
    assert_eq!(f.escrow.total_released_value(), TERM_AMOUNT);
    assert_eq!(f.escrow.released_term_count(), 1);
}

#[test]
fn analytics_are_unchanged_by_pruning_terminal_grants() {
    let f = setup();
    let grant_id = f.create();
    f.escrow.cancel_grant(&grant_id);
    let before = f.escrow.analytics();

    f.escrow.prune(&soroban_sdk::vec![&f.env, grant_id]);

    let after = f.escrow.analytics();
    assert_eq!(before, after);
    assert_eq!(after.total_locked, 0);
    assert_eq!(after.active_grants, 0);
    assert_eq!(after.total_refunded, TERM_AMOUNT * i128::from(TERMS));
}

#[test]
fn locked_amount_rejects_unknown_grants() {
    let f = setup();
    assert_eq!(
        typed_err(f.escrow.try_locked_amount(&99)),
        EscrowError::GrantNotFound
    );
}
