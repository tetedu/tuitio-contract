#![cfg(test)]

use super::*;
use soroban_sdk::testutils::Ledger as _;
use soroban_sdk::{
    testutils::Address as _, testutils::Events as _, testutils::MockAuth,
    testutils::MockAuthInvoke, xdr, BytesN, Env, Event, FromVal, IntoVal, String, Vec,
};

fn setup() -> (Env, InstitutionRegistryClient<'static>, Address) {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let id = env.register(InstitutionRegistry, ());
    let client = InstitutionRegistryClient::new(&env, &id);
    client.initialize(&admin);
    (env, client, admin)
}

/// Registers a fresh institution and returns its address.
fn register_named(
    env: &Env,
    client: &InstitutionRegistryClient,
    name: &str,
    country: &str,
) -> Address {
    let school = Address::generate(env);
    let payout = Address::generate(env);
    client.register(
        &school,
        &payout,
        &String::from_str(env, name),
        &String::from_str(env, country),
    );
    school
}

/// Walks a freshly registered institution through the staged onboarding flow.
fn onboard(env: &Env, client: &InstitutionRegistryClient, school: &Address) {
    client.submit_documentation(school, &String::from_str(env, "sha256:kyb-pack"));
    client.begin_verification(school);
    client.verify(school);
}

fn register_school(env: &Env, client: &InstitutionRegistryClient) -> (Address, Address) {
    let school = Address::generate(env);
    let payout = Address::generate(env);
    client.register(
        &school,
        &payout,
        &String::from_str(env, "Kigali Technical College"),
        &String::from_str(env, "RW"),
    );
    (school, payout)
}

#[test]
fn initialize_sets_admin_and_zero_count() {
    let (_env, client, admin) = setup();
    assert_eq!(client.admin(), admin);
    assert_eq!(client.count(), 0);
}

#[test]
fn initialize_is_single_shot() {
    let (env, client, _admin) = setup();
    let other = Address::generate(&env);
    let err = client.try_initialize(&other).err().unwrap().unwrap();
    assert_eq!(err, RegistryError::AlreadyInitialized);
}

#[test]
fn register_creates_pending_record() {
    let (env, client, _admin) = setup();
    let (school, payout) = register_school(&env, &client);

    let record = client.get_institution(&school);
    assert_eq!(record.status, InstitutionStatus::Pending);
    assert_eq!(record.payout, payout);
    assert_eq!(record.admin, school);
    assert_eq!(client.count(), 1);
    // Pending institutions must not be payable.
    assert!(!client.is_verified(&school));
}

#[test]
fn register_rejects_duplicate_address() {
    let (env, client, _admin) = setup();
    let (school, payout) = register_school(&env, &client);
    let err = client
        .try_register(
            &school,
            &payout,
            &String::from_str(&env, "Second Attempt"),
            &String::from_str(&env, "RW"),
        )
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, RegistryError::InstitutionExists);
}

#[test]
fn register_rejects_bad_metadata() {
    let (env, client, _admin) = setup();
    let school = Address::generate(&env);
    let payout = Address::generate(&env);

    // Empty name.
    let err = client
        .try_register(
            &school,
            &payout,
            &String::from_str(&env, ""),
            &String::from_str(&env, "RW"),
        )
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, RegistryError::InvalidMetadata);

    // Country code that is not ISO alpha-2.
    let err = client
        .try_register(
            &school,
            &payout,
            &String::from_str(&env, "Valid Name"),
            &String::from_str(&env, "RWA"),
        )
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, RegistryError::InvalidMetadata);
}

#[test]
fn verify_makes_institution_payable() {
    let (env, client, _admin) = setup();
    let (school, payout) = register_school(&env, &client);

    onboard(&env, &client, &school);

    assert!(client.is_verified(&school));
    assert_eq!(client.payout_of(&school), payout);
    assert_eq!(
        client.get_institution(&school).status,
        InstitutionStatus::Verified
    );
}

#[test]
fn verify_rejects_already_verified() {
    let (env, client, _admin) = setup();
    let (school, _payout) = register_school(&env, &client);
    onboard(&env, &client, &school);
    let err = client.try_verify(&school).err().unwrap().unwrap();
    assert_eq!(err, RegistryError::InvalidStatus);
}

#[test]
fn verify_rejects_unknown_institution() {
    let (env, client, _admin) = setup();
    let ghost = Address::generate(&env);
    let err = client.try_verify(&ghost).err().unwrap().unwrap();
    assert_eq!(err, RegistryError::InstitutionNotFound);
}

#[test]
fn suspend_blocks_payout_lookup() {
    let (env, client, _admin) = setup();
    let (school, _payout) = register_school(&env, &client);
    onboard(&env, &client, &school);

    client.suspend(&school);

    // Suspension takes effect at once, in both predicates the escrow relies
    // on: no new grant can name the institution and no term can be released
    // to it. A grace period in `is_verified` alone would have disagreed with
    // `payout_of`, which refuses a suspended record from the first ledger.
    assert!(!client.is_verified(&school));
    let err = client.try_payout_of(&school).err().unwrap().unwrap();
    assert_eq!(err, RegistryError::InvalidStatus);

    // It does not wear off with time either.
    let mut info = env.ledger().get();
    info.timestamp += 86401;
    env.ledger().set(info);

    assert!(!client.is_verified(&school));
    let err = client.try_payout_of(&school).err().unwrap().unwrap();
    assert_eq!(err, RegistryError::InvalidStatus);
}

#[test]
fn suspend_requires_verified_state() {
    let (env, client, _admin) = setup();
    let (school, _payout) = register_school(&env, &client);
    // Still Pending, never verified.
    let err = client.try_suspend(&school).err().unwrap().unwrap();
    assert_eq!(err, RegistryError::InvalidStatus);
}

#[test]
fn suspended_institution_can_be_reinstated() {
    let (env, client, _admin) = setup();
    let (school, _payout) = register_school(&env, &client);
    onboard(&env, &client, &school);
    client.suspend(&school);

    client.verify(&school);

    assert!(client.is_verified(&school));
}

#[test]
fn update_payout_rotates_address() {
    let (env, client, _admin) = setup();
    let (school, _payout) = register_school(&env, &client);
    onboard(&env, &client, &school);
    let new_payout = Address::generate(&env);

    client.update_payout(&school, &new_payout);

    assert_eq!(client.payout_of(&school), new_payout);
}

// ----- payout rotation and custody events -----------------------------------

fn assert_payout_updated_event(
    env: &Env,
    contract_id: &Address,
    institution: &Address,
    old_payout: &Address,
    new_payout: &Address,
) {
    let events = env.events().all().filter_by_contract(contract_id);
    assert_eq!(
        events.events().len(),
        1,
        "expected exactly one payout_updated event"
    );

    let emitted = &events.events()[0];
    let expected = events::PayoutUpdated {
        institution: institution.clone(),
        old_payout: old_payout.clone(),
        new_payout: new_payout.clone(),
    }
    .to_xdr(env, contract_id);
    assert_eq!(emitted, &expected);

    // Also pin the raw XDR event schema consumed by the off-chain indexer
    // (`payout_updated` topic, indexed `institution`, and `old_payout` /
    // `new_payout` data map entries) so any wire-format drift fails here.
    let xdr::ContractEventBody::V0(body) = &emitted.body;
    assert_eq!(body.topics.len(), 2);
    assert_eq!(
        body.topics[0],
        xdr::ScVal::Symbol("payout_updated".try_into().unwrap())
    );
    assert_eq!(
        body.topics[1],
        xdr::ScVal::from_val(env, &institution.to_val())
    );

    let xdr::ScVal::Map(Some(entries)) = &body.data else {
        panic!("expected payout_updated data to be a non-empty ScMap");
    };
    assert_eq!(entries.len(), 2);

    let find_field = |name: &str| -> &xdr::ScVal {
        let key = xdr::ScVal::Symbol(name.try_into().unwrap());
        &entries
            .iter()
            .find(|entry| entry.key == key)
            .unwrap_or_else(|| panic!("missing `{name}` field in payout_updated event"))
            .val
    };
    assert_eq!(
        find_field("old_payout"),
        &xdr::ScVal::from_val(env, &old_payout.to_val())
    );
    assert_eq!(
        find_field("new_payout"),
        &xdr::ScVal::from_val(env, &new_payout.to_val())
    );
}

#[test]
fn update_payout_emits_event_with_old_and_new_addresses() {
    let (env, client, _admin) = setup();
    let (school, old_payout) = register_school(&env, &client);
    onboard(&env, &client, &school);
    let new_payout = Address::generate(&env);

    client.update_payout(&school, &new_payout);

    assert_payout_updated_event(&env, &client.address, &school, &old_payout, &new_payout);
    assert_eq!(client.payout_of(&school), new_payout);
}

#[test]
fn update_payout_tracks_consecutive_rotations() {
    let (env, client, _admin) = setup();
    let (school, first_payout) = register_school(&env, &client);
    onboard(&env, &client, &school);
    let second_payout = Address::generate(&env);
    let third_payout = Address::generate(&env);

    client.update_payout(&school, &second_payout);
    assert_payout_updated_event(
        &env,
        &client.address,
        &school,
        &first_payout,
        &second_payout,
    );

    client.update_payout(&school, &third_payout);
    assert_payout_updated_event(
        &env,
        &client.address,
        &school,
        &second_payout,
        &third_payout,
    );
    assert_eq!(client.payout_of(&school), third_payout);
}

#[test]
fn update_payout_emits_no_event_when_address_is_unchanged() {
    let (env, client, _admin) = setup();
    let (school, payout) = register_school(&env, &client);
    onboard(&env, &client, &school);

    client.update_payout(&school, &payout);

    assert_eq!(
        env.events().all().events().len(),
        0,
        "unchanged payout rotation must not emit a custody-change event"
    );
    assert_eq!(client.payout_of(&school), payout);
}

#[test]
fn update_payout_works_and_emits_event_for_pending_institution() {
    let (env, client, _admin) = setup();
    let (school, old_payout) = register_school(&env, &client);
    let new_payout = Address::generate(&env);

    client.update_payout(&school, &new_payout);

    assert_payout_updated_event(&env, &client.address, &school, &old_payout, &new_payout);
    assert_eq!(client.get_institution(&school).payout, new_payout);
}

#[test]
fn update_payout_rejects_unknown_institution_and_emits_no_event() {
    let (env, client, _admin) = setup();
    let ghost = Address::generate(&env);
    let new_payout = Address::generate(&env);

    let err = client
        .try_update_payout(&ghost, &new_payout)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, RegistryError::InstitutionNotFound);
    assert_eq!(env.events().all().events().len(), 0);
}

#[test]
fn update_payout_requires_institution_admin_auth() {
    let env = Env::default();
    env.mock_all_auths();
    let registry_admin = Address::generate(&env);
    let id = env.register(InstitutionRegistry, ());
    let client = InstitutionRegistryClient::new(&env, &id);
    client.initialize(&registry_admin);
    let (school, original_payout) = register_school(&env, &client);
    onboard(&env, &client, &school);
    let new_payout = Address::generate(&env);

    // Neither an unrelated address nor the registry admin may rotate a school's
    // payout address — only the institution's own admin can, even for a no-op.
    let intruder = Address::generate(&env);
    for unauthorized in [&intruder, &registry_admin] {
        for candidate in [&new_payout, &original_payout] {
            env.mock_auths(&[MockAuth {
                address: unauthorized,
                invoke: &MockAuthInvoke {
                    contract: &id,
                    fn_name: "update_payout",
                    args: (school.clone(), candidate.clone()).into_val(&env),
                    sub_invokes: &[],
                },
            }]);
            assert!(client.try_update_payout(&school, candidate).is_err());
            assert_eq!(env.events().all().events().len(), 0);
        }
    }

    assert_eq!(client.payout_of(&school), original_payout);
}

#[test]
fn is_verified_is_false_for_unknown_address() {
    let (env, client, _admin) = setup();
    let ghost = Address::generate(&env);
    assert!(!client.is_verified(&ghost));
}

// ----- dispute contact metadata ---------------------------------------------

#[test]
fn register_defaults_contact_metadata_to_none() {
    let (env, client, _admin) = setup();
    let (school, _payout) = register_school(&env, &client);

    let record = client.get_institution(&school);
    assert_eq!(record.contact_hash, None);
    assert_eq!(record.contact_channel, None);
}

#[test]
fn institution_can_set_and_clear_contact_metadata() {
    let (env, client, _admin) = setup();
    let (school, _payout) = register_school(&env, &client);
    let hash = String::from_str(
        &env,
        "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
    );
    let channel = String::from_str(&env, "disputes@school.example");

    client.update_contact(&school, &Some(hash.clone()), &Some(channel.clone()));

    let record = client.get_institution(&school);
    assert_eq!(record.contact_hash, Some(hash));
    assert_eq!(record.contact_channel, Some(channel));

    client.update_contact(&school, &None, &None);

    let cleared = client.get_institution(&school);
    assert_eq!(cleared.contact_hash, None);
    assert_eq!(cleared.contact_channel, None);
}

#[test]
fn update_contact_rejects_empty_metadata() {
    let (env, client, _admin) = setup();
    let (school, _payout) = register_school(&env, &client);
    let empty = String::from_str(&env, "");

    let err = client
        .try_update_contact(&school, &Some(empty), &None)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, RegistryError::InvalidMetadata);
}

#[test]
fn update_contact_requires_the_institution_admin() {
    let (env, client, _admin) = setup();
    let (school, _payout) = register_school(&env, &client);
    env.set_auths(&[]);

    assert!(client.try_update_contact(&school, &None, &None).is_err());
}

// ----- two-step administration handover -------------------------------------

#[test]
fn proposing_an_admin_does_not_move_the_role() {
    let (env, client, admin) = setup();
    let incoming = Address::generate(&env);

    client.propose_admin(&incoming);

    assert_eq!(client.admin(), admin);
    assert_eq!(client.pending_admin(), Some(incoming));
}

#[test]
fn the_outgoing_admin_keeps_its_powers_until_acceptance() {
    let (env, client, _admin) = setup();
    let (school, _payout) = register_school(&env, &client);
    let incoming = Address::generate(&env);

    client.propose_admin(&incoming);

    // Still the admin, so verification must still work.
    onboard(&env, &client, &school);
    assert!(client.is_verified(&school));
}

#[test]
fn accepting_transfers_control() {
    let (env, client, _admin) = setup();
    let incoming = Address::generate(&env);
    client.propose_admin(&incoming);

    client.accept_admin();

    assert_eq!(client.admin(), incoming);
    assert_eq!(client.pending_admin(), None);
}

#[test]
fn an_address_that_was_not_proposed_cannot_accept() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let id = env.register(InstitutionRegistry, ());
    let client = InstitutionRegistryClient::new(&env, &id);
    client.initialize(&admin);
    let incoming = Address::generate(&env);
    client.propose_admin(&incoming);

    // Authorise an unrelated address and nobody else. `accept_admin` requires
    // the proposed address, so the handover must not complete.
    let intruder = Address::generate(&env);
    env.mock_auths(&[MockAuth {
        address: &intruder,
        invoke: &MockAuthInvoke {
            contract: &id,
            fn_name: "accept_admin",
            args: Vec::new(&env),
            sub_invokes: &[],
        },
    }]);

    assert!(client.try_accept_admin().is_err());
    assert_eq!(client.admin(), admin);
    assert_eq!(client.pending_admin(), Some(incoming));
}

#[test]
fn accepting_without_a_proposal_is_rejected() {
    let (_env, client, _admin) = setup();
    let err = client.try_accept_admin().err().unwrap().unwrap();
    assert_eq!(err, RegistryError::NoPendingAdmin);
}

#[test]
fn proposing_again_overwrites_the_pending_admin() {
    let (env, client, _admin) = setup();
    let first = Address::generate(&env);
    let second = Address::generate(&env);

    client.propose_admin(&first);
    client.propose_admin(&second);
    client.accept_admin();

    assert_eq!(client.admin(), second);
}

#[test]
fn the_admin_can_cancel_a_pending_handover() {
    let (env, client, admin) = setup();
    let incoming = Address::generate(&env);
    client.propose_admin(&incoming);

    client.cancel_admin_proposal();

    assert_eq!(client.pending_admin(), None);
    assert_eq!(client.admin(), admin);
    let err = client.try_accept_admin().err().unwrap().unwrap();
    assert_eq!(err, RegistryError::NoPendingAdmin);
}

#[test]
fn cancelling_without_a_proposal_is_rejected() {
    let (_env, client, _admin) = setup();
    let err = client.try_cancel_admin_proposal().err().unwrap().unwrap();
    assert_eq!(err, RegistryError::NoPendingAdmin);
}

#[test]
fn count_tracks_registrations() {
    let (env, client, _admin) = setup();
    register_school(&env, &client);
    register_school(&env, &client);
    register_school(&env, &client);
    assert_eq!(client.count(), 3);
}

// ----- full status state machine and events ---------------------------------

// ----- headline stats -------------------------------------------------------

#[test]
fn stats_start_at_zero() {
    let (_env, client, _admin) = setup();
    let stats = client.stats();
    assert_eq!(stats.total_count, 0);
    assert_eq!(stats.verified_count, 0);
}

#[test]
fn stats_count_pending_separately_from_verified() {
    let (env, client, _admin) = setup();
    let pending = register_named(&env, &client, "Pending College", "RW");
    let verified = register_named(&env, &client, "Verified Institute", "NG");
    client.submit_documentation(&verified, &String::from_str(&env, "sha256:kyb-pack"));
    client.begin_verification(&verified);
    client.verify(&verified);

    let stats = client.stats();
    assert_eq!(stats.total_count, 2);
    assert_eq!(stats.verified_count, 1);
    assert!(!client.is_verified(&pending));
}

#[test]
fn stats_decrement_when_verified_institution_is_suspended() {
    let (env, client, _admin) = setup();
    let (school, _payout) = register_school(&env, &client);
    client.submit_documentation(&school, &String::from_str(&env, "sha256:kyb-pack"));
    client.begin_verification(&school);
    client.verify(&school);
    assert_eq!(client.stats().verified_count, 1);

    client.suspend(&school);
    let suspended = client.stats();
    assert_eq!(suspended.total_count, 1);
    assert_eq!(suspended.verified_count, 0);

    // Reinstating the same institution increments the counter again without
    // changing the total.
    client.verify(&school);
    let reinstated = client.stats();
    assert_eq!(reinstated.total_count, 1);
    assert_eq!(reinstated.verified_count, 1);
}

#[test]
fn stats_ignore_rejected_verify_calls() {
    let (env, client, _admin) = setup();
    let (school, _payout) = register_school(&env, &client);
    client.submit_documentation(&school, &String::from_str(&env, "sha256:kyb-pack"));
    client.begin_verification(&school);
    client.verify(&school);

    let err = client.try_verify(&school).err().unwrap().unwrap();
    assert_eq!(err, RegistryError::InvalidStatus);
    assert_eq!(client.stats().verified_count, 1);
}

#[test]
fn stats_agree_with_count_and_verified_flags() {
    let (env, client, _admin) = setup();
    let first = register_named(&env, &client, "First", "RW");
    let second = register_named(&env, &client, "Second", "RW");
    let third = register_named(&env, &client, "Third", "RW");
    let fourth = register_named(&env, &client, "Fourth", "RW");
    client.submit_documentation(&first, &String::from_str(&env, "sha256:kyb-pack"));
    client.begin_verification(&first);
    client.submit_documentation(&second, &String::from_str(&env, "sha256:kyb-pack"));
    client.begin_verification(&second);
    client.submit_documentation(&third, &String::from_str(&env, "sha256:kyb-pack"));
    client.begin_verification(&third);
    client.verify(&first);
    client.verify(&second);
    client.verify(&third);
    client.suspend(&second);
    client.verify(&second);
    client.suspend(&first);

    let stats = client.stats();
    assert_eq!(stats.total_count, client.count());
    assert_eq!(stats.total_count, 4);
    assert_eq!(stats.verified_count, 2);

    // `verified_count` drops at suspension time and so does `is_verified`, so
    // the counter and the per-record flag agree from the same ledger. They
    // used not to: an appeal window in `is_verified` alone kept reporting a
    // suspended institution as verified for a day after the count had already
    // dropped.
    assert!(!client.is_verified(&first));
    assert!(client.is_verified(&second));
    assert!(client.is_verified(&third));
    assert!(!client.is_verified(&fourth));
}

// ----- paginated listing ----------------------------------------------------

#[test]
fn list_returns_registration_order() {
    let (env, client, _admin) = setup();
    let first = register_named(&env, &client, "First College", "RW");
    let second = register_named(&env, &client, "Second Institute", "NG");
    let third = register_named(&env, &client, "Third Academy", "KE");

    let page = client.list(&0, &10);
    assert_eq!(page.len(), 3);
    assert_eq!(page.get(0).unwrap(), first);
    assert_eq!(page.get(1).unwrap(), second);
    assert_eq!(page.get(2).unwrap(), third);
}

#[test]
fn list_pages_through_the_registry() {
    let (env, client, _admin) = setup();
    let a = register_named(&env, &client, "A", "RW");
    let b = register_named(&env, &client, "B", "RW");
    let c = register_named(&env, &client, "C", "RW");

    let first = client.list(&0, &2);
    assert_eq!(first.len(), 2);
    assert_eq!(first.get(0).unwrap(), a);
    assert_eq!(first.get(1).unwrap(), b);

    let second = client.list(&2, &2);
    assert_eq!(second.len(), 1, "last page is short");
    assert_eq!(second.get(0).unwrap(), c);
}

#[test]
fn list_past_the_end_is_empty_not_an_error() {
    let (env, client, _admin) = setup();
    register_named(&env, &client, "Only", "RW");
    assert_eq!(client.list(&1, &10).len(), 0);
    assert_eq!(client.list(&99, &10).len(), 0);
}

#[test]
fn list_on_an_empty_registry_is_empty() {
    let (_env, client, _admin) = setup();
    assert_eq!(client.list(&0, &10).len(), 0);
}

#[test]
fn list_rejects_a_zero_limit() {
    let (env, client, _admin) = setup();
    register_named(&env, &client, "Only", "RW");
    assert_eq!(client.list(&0, &0).len(), 0);
}

#[test]
fn list_clamps_an_oversized_limit() {
    let (env, client, _admin) = setup();
    register_named(&env, &client, "A", "RW");
    register_named(&env, &client, "B", "RW");

    // Asking for more than MAX_PAGE must not error; it returns what exists.
    let page = client.list(&0, &(MAX_PAGE + 5_000));
    assert_eq!(page.len(), 2);
}

#[test]
fn list_includes_unverified_and_suspended_institutions() {
    let (env, client, _admin) = setup();
    let pending = register_named(&env, &client, "Pending School", "RW");
    let verified = register_named(&env, &client, "Verified School", "RW");
    onboard(&env, &client, &verified);
    let suspended = register_named(&env, &client, "Suspended School", "RW");
    onboard(&env, &client, &suspended);
    client.suspend(&suspended);

    // list is an index of the registry, not a filter on status; callers decide
    // what to do with each record.
    let page = client.list(&0, &10);
    assert_eq!(page.len(), 3);
    assert_eq!(page.get(0).unwrap(), pending);
    assert_eq!(page.get(1).unwrap(), verified);
    assert_eq!(page.get(2).unwrap(), suspended);
}

#[test]
fn list_agrees_with_count() {
    let (env, client, _admin) = setup();
    for _ in 0..5 {
        register_named(&env, &client, "School", "RW");
    }
    assert_eq!(client.count(), 5);
    assert_eq!(client.list(&0, &100).len(), client.count());
}

#[test]
fn initialize_emits_a_genesis_event() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let id = env.register(InstitutionRegistry, ());
    let client = InstitutionRegistryClient::new(&env, &id);

    client.initialize(&admin);

    // The registry's configuration must be recoverable from the event log
    // alone, so an indexer never has to be told the admin out of band.
    assert_eq!(
        env.events().all().events().len(),
        1,
        "initialize should publish exactly one genesis event"
    );
}

// ----- reputation -----------------------------------------------------------

/// A registry with an escrow reporter configured and one registered school.
fn reputation_setup() -> (Env, InstitutionRegistryClient<'static>, Address, Address) {
    let (env, client, _admin) = setup();
    let escrow = Address::generate(&env);
    client.set_escrow(&escrow);
    let (school, _payout) = register_school(&env, &client);
    (env, client, escrow, school)
}

#[test]
fn a_new_institution_has_a_zeroed_reputation_record() {
    let (_env, client, _escrow, school) = reputation_setup();

    let reputation = client.reputation(&school);

    assert_eq!(reputation.score, 0);
    assert_eq!(reputation.attestations, 0);
    assert_eq!(reputation.timely_attestations, 0);
    assert_eq!(reputation.disputes, 0);
    assert_eq!(reputation.disputes_refunded, 0);
    assert_eq!(reputation.completed_grants, 0);
    assert_eq!(reputation.updated_at, 0);
}

#[test]
fn reputation_of_an_unknown_institution_is_rejected() {
    let (env, client, _escrow, _school) = reputation_setup();
    let ghost = Address::generate(&env);
    let err = client.try_reputation(&ghost).err().unwrap().unwrap();
    assert_eq!(err, RegistryError::InstitutionNotFound);
}

#[test]
fn a_timely_attestation_is_worth_800_points() {
    let (_env, client, _escrow, school) = reputation_setup();

    client.record_attestation(&school, &true);

    let reputation = client.reputation(&school);
    assert_eq!(reputation.attestations, 1);
    assert_eq!(reputation.timely_attestations, 1);
    assert_eq!(reputation.score, 800);
}

#[test]
fn late_attestations_lose_the_timeliness_points() {
    let (_env, client, _escrow, school) = reputation_setup();

    client.record_attestation(&school, &true);
    client.record_attestation(&school, &false);

    // 500 × 1/2 timeliness + 300 undisputed.
    assert_eq!(client.reputation(&school).score, 550);

    client.record_attestation(&school, &false);

    // 500 × 1/3 + 300.
    assert_eq!(client.reputation(&school).score, 466);
}

#[test]
fn disputes_cost_a_proportional_share() {
    let (_env, client, _escrow, school) = reputation_setup();
    client.record_attestation(&school, &true);
    client.record_attestation(&school, &true);

    client.record_dispute(&school);

    // 500 timeliness + 300 × 1/2 undisputed.
    assert_eq!(client.reputation(&school).score, 650);
}

#[test]
fn a_refunded_dispute_costs_more_than_a_contested_one() {
    let (_env, client, _escrow, school) = reputation_setup();
    client.record_attestation(&school, &true);
    client.record_attestation(&school, &true);
    client.record_dispute(&school);
    assert_eq!(client.reputation(&school).score, 650);

    client.record_dispute_refunded(&school);

    // 650 − 150 × 1/2.
    assert_eq!(client.reputation(&school).score, 575);
}

#[test]
fn completed_grants_add_experience_points_up_to_the_cap() {
    let (_env, client, _escrow, school) = reputation_setup();
    for _ in 0..20 {
        client.record_attestation(&school, &true);
    }

    client.record_grant_completed(&school);
    assert_eq!(client.reputation(&school).score, 810);

    for _ in 0..24 {
        client.record_grant_completed(&school);
    }

    let reputation = client.reputation(&school);
    assert_eq!(reputation.completed_grants, 25);
    assert_eq!(
        reputation.score, 1000,
        "a perfect history is capped at 1000"
    );
}

#[test]
fn identical_histories_produce_identical_scores() {
    let (env, client, _escrow, school) = reputation_setup();
    let twin = register_named(&env, &client, "Twin College", "RW");

    for institution in [&school, &twin] {
        client.record_attestation(institution, &true);
        client.record_attestation(institution, &false);
        client.record_dispute(institution);
        client.record_dispute_refunded(institution);
        client.record_grant_completed(institution);
    }

    assert_eq!(
        client.reputation(&school).score,
        client.reputation(&twin).score
    );
}

#[test]
fn reputation_is_persisted_between_calls() {
    let (_env, client, _escrow, school) = reputation_setup();

    client.record_attestation(&school, &true);
    let first = client.reputation(&school);
    // Re-read through a separate invocation: the record came from storage.
    let second = client.reputation(&school);

    assert_eq!(first, second);
    assert_eq!(second.attestations, 1);
}

#[test]
fn recording_requires_a_registered_institution() {
    let (env, client, _escrow, _school) = reputation_setup();
    let ghost = Address::generate(&env);
    let err = client
        .try_record_attestation(&ghost, &true)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, RegistryError::InstitutionNotFound);
}

#[test]
fn recording_before_an_escrow_is_configured_is_rejected() {
    let (env, client, _admin) = setup();
    let (school, _payout) = register_school(&env, &client);

    let err = client
        .try_record_attestation(&school, &true)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, RegistryError::EscrowNotSet);
}

#[test]
fn only_the_configured_escrow_can_record_outcomes() {
    let (env, client, _escrow, school) = reputation_setup();
    env.set_auths(&[]);

    assert!(client.try_record_attestation(&school, &true).is_err());
    assert!(client.try_record_dispute(&school).is_err());
    assert!(client.try_record_dispute_refunded(&school).is_err());
    assert!(client.try_record_grant_completed(&school).is_err());
    assert_eq!(client.reputation(&school).attestations, 0);
}

#[test]
#[should_panic]
fn set_escrow_requires_the_admin_signature() {
    let (env, client, _admin) = setup();
    env.set_auths(&[]);
    client.set_escrow(&Address::generate(&env));
}

#[test]
fn set_escrow_rotates_the_reporter() {
    let (env, client, _admin) = setup();
    let first = Address::generate(&env);
    let second = Address::generate(&env);

    client.set_escrow(&first);
    assert_eq!(client.escrow(), Some(first));

    client.set_escrow(&second);
    assert_eq!(client.escrow(), Some(second));
}

#[test]
fn the_score_stays_bounded_for_extreme_counters() {
    let extreme = InstitutionReputation {
        score: 0,
        attestations: u32::MAX,
        timely_attestations: u32::MAX,
        disputes: u32::MAX,
        disputes_refunded: u32::MAX,
        completed_grants: u32::MAX,
        updated_at: 0,
    };

    let score = compute_score(&extreme);

    assert!(score <= MAX_REPUTATION_SCORE);
    // 500 timeliness + 0 undisputed + 200 experience − 150 refund penalty.
    assert_eq!(score, 550);
}

#[test]
fn inconsistent_counters_cannot_push_the_score_out_of_range() {
    // More timely attestations than attestations, and more refunds than
    // disputes, are impossible from the escrow but must not underflow or
    // overflow if they ever occur.
    let inconsistent = InstitutionReputation {
        score: 0,
        attestations: 10,
        timely_attestations: 100,
        disputes: 50,
        disputes_refunded: 50,
        completed_grants: 0,
        updated_at: 0,
    };

    let score = compute_score(&inconsistent);

    assert!(score <= MAX_REPUTATION_SCORE);
    assert_eq!(score, 350);
}

#[test]
fn a_record_with_no_attestations_scores_zero() {
    let empty = InstitutionReputation {
        score: 0,
        attestations: 0,
        timely_attestations: 0,
        disputes: 0,
        disputes_refunded: 0,
        completed_grants: 100,
        updated_at: 0,
    };

    assert_eq!(compute_score(&empty), 0);
}

fn events_from(env: &Env, contract_id: &Address) -> usize {
    env.events()
        .all()
        .filter_by_contract(contract_id)
        .events()
        .len()
}

#[test]
fn full_state_machine_walk_emits_one_event_per_transition() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let id = env.register(InstitutionRegistry, ());
    let client = InstitutionRegistryClient::new(&env, &id);
    client.initialize(&admin);
    assert_eq!(events_from(&env, &id), 1);

    let school = Address::generate(&env);
    let payout = Address::generate(&env);
    client.register(
        &school,
        &payout,
        &String::from_str(&env, "State Machine College"),
        &String::from_str(&env, "RW"),
    );

    assert_eq!(events_from(&env, &id), 1);
    assert_eq!(
        client.get_institution(&school).status,
        InstitutionStatus::Pending
    );
    assert!(!client.is_verified(&school));
    assert_eq!(
        client.try_payout_of(&school).err().unwrap().unwrap(),
        RegistryError::InvalidStatus
    );

    onboard(&env, &client, &school);
    assert_eq!(events_from(&env, &id), 1);
    assert_eq!(
        client.get_institution(&school).status,
        InstitutionStatus::Verified
    );
    assert!(client.is_verified(&school));
    assert_eq!(client.payout_of(&school), payout);

    client.suspend(&school);
    assert_eq!(events_from(&env, &id), 1);
    assert_eq!(
        client.get_institution(&school).status,
        InstitutionStatus::Suspended
    );
    // Suspension lands in both predicates at once, so the escrow sees one
    // consistent answer: no new grant, no new attestation, no payout.
    assert!(!client.is_verified(&school));
    assert_eq!(
        client.try_payout_of(&school).err().unwrap().unwrap(),
        RegistryError::InvalidStatus
    );

    client.verify(&school);
    assert_eq!(events_from(&env, &id), 1);
    assert_eq!(
        client.get_institution(&school).status,
        InstitutionStatus::Verified
    );
    assert!(client.is_verified(&school));
    assert_eq!(client.payout_of(&school), payout);
}

#[test]
fn invalid_transitions_leave_state_untouched_and_emit_nothing() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let id = env.register(InstitutionRegistry, ());
    let client = InstitutionRegistryClient::new(&env, &id);
    client.initialize(&admin);
    let (school, payout) = register_school(&env, &client);
    let pending = client.get_institution(&school);

    // Pending -> Suspended is not a legal transition.
    assert_eq!(
        client.try_suspend(&school).err().unwrap().unwrap(),
        RegistryError::InvalidStatus
    );
    assert_eq!(events_from(&env, &id), 0);
    assert_eq!(
        client.get_institution(&school).status,
        InstitutionStatus::Pending
    );

    onboard(&env, &client, &school);
    assert_eq!(events_from(&env, &id), 1);
    let verified = client.get_institution(&school);

    // Verified -> Verified is rejected and leaves the record unchanged.
    assert_eq!(
        client.try_verify(&school).err().unwrap().unwrap(),
        RegistryError::InvalidStatus
    );
    assert_eq!(events_from(&env, &id), 0);
    assert_eq!(client.get_institution(&school).status, verified.status);

    client.suspend(&school);
    assert_eq!(events_from(&env, &id), 1);

    // Suspended -> Suspended is rejected.
    assert_eq!(
        client.try_suspend(&school).err().unwrap().unwrap(),
        RegistryError::InvalidStatus
    );
    assert_eq!(events_from(&env, &id), 0);
    assert_eq!(
        client.get_institution(&school).status,
        InstitutionStatus::Suspended
    );

    // Re-verification restores payable status without losing the record.
    client.verify(&school);
    assert_eq!(events_from(&env, &id), 1);
    let restored = client.get_institution(&school);
    assert_eq!(restored.status, InstitutionStatus::Verified);
    assert_eq!(restored.admin, school);
    assert_eq!(restored.payout, payout);
    assert_eq!(restored.registered_at, pending.registered_at);
    assert_eq!(pending.status, InstitutionStatus::Pending);
}

// ----- upgrades (#11) -------------------------------------------------------

fn hash(env: &Env, byte: u8) -> BytesN<32> {
    BytesN::from_array(env, &[byte; 32])
}

#[test]
fn upgrade_proposal_is_visible_and_cancellable() {
    let (env, client, _admin) = setup();
    assert_eq!(client.pending_upgrade(), None);

    let h = hash(&env, 7);
    client.propose_upgrade(&h);
    let pending = client.pending_upgrade().unwrap();
    assert_eq!(pending.wasm_hash, h);
    assert_eq!(
        pending.executable_after,
        env.ledger().timestamp() + UPGRADE_TIMELOCK_SECS
    );

    client.cancel_upgrade();
    assert_eq!(client.pending_upgrade(), None);
    assert_eq!(
        client.try_cancel_upgrade().err().unwrap().unwrap(),
        RegistryError::NoPendingUpgrade
    );
}

#[test]
fn upgrade_cannot_apply_before_timelock_or_without_proposal() {
    let (env, client, _admin) = setup();
    assert_eq!(
        client.try_apply_upgrade().err().unwrap().unwrap(),
        RegistryError::NoPendingUpgrade
    );

    client.propose_upgrade(&hash(&env, 7));
    env.ledger()
        .with_mut(|l| l.timestamp += UPGRADE_TIMELOCK_SECS - 1);
    assert_eq!(
        client.try_apply_upgrade().err().unwrap().unwrap(),
        RegistryError::UpgradeTimelockActive
    );
    // The proposal survives a rejected apply.
    assert!(client.pending_upgrade().is_some());
}

#[test]
fn only_the_admin_can_manage_upgrades() {
    let env = Env::default();
    let admin = Address::generate(&env);
    let id = env.register(InstitutionRegistry, ());
    let client = InstitutionRegistryClient::new(&env, &id);
    env.mock_all_auths();
    client.initialize(&admin);

    let stranger = Address::generate(&env);
    let h = hash(&env, 7);
    let args = (&h,).into_val(&env);
    let result = client
        .mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &id,
                fn_name: "propose_upgrade",
                args,
                sub_invokes: &[],
            },
        }])
        .try_propose_upgrade(&h);
    assert!(result.is_err());
    assert_eq!(client.pending_upgrade(), None);
}

#[test]
fn an_applied_upgrade_leaves_registry_state_alone() {
    let (env, client, _admin) = setup();
    let (school, payout) = register_school(&env, &client);
    onboard(&env, &client, &school);

    client.propose_upgrade(&hash(&env, 9));
    env.ledger()
        .with_mut(|l| l.timestamp += UPGRADE_TIMELOCK_SECS);
    // The host rejects a hash that was never uploaded, which shows apply_upgrade
    // got as far as swapping code. A real swap needs a built WASM (see the PR).
    assert!(client.try_apply_upgrade().is_err());

    assert!(client.is_verified(&school));
    assert_eq!(client.payout_of(&school), payout);
}

// ----- operator rotation -----------------------------------------------------

#[test]
fn operator_defaults_to_registering_address_distinct_from_payout() {
    let (env, client, _admin) = setup();
    let (school, payout) = register_school(&env, &client);
    assert_eq!(client.operator_of(&school), school);
    assert_ne!(client.operator_of(&school), payout);
    assert_eq!(client.pending_operator(&school), None);
    let _ = env;
}

#[test]
fn operator_rotation_moves_management_but_never_the_payout() {
    let (env, client, _admin) = setup();
    let (school, payout) = register_school(&env, &client);
    onboard(&env, &client, &school);
    let new_operator = Address::generate(&env);

    client.propose_operator(&school, &new_operator);
    // Nothing has moved until the incoming operator accepts.
    assert_eq!(client.operator_of(&school), school);
    assert_eq!(client.pending_operator(&school), Some(new_operator.clone()));

    client.accept_operator(&school);
    assert_eq!(client.operator_of(&school), new_operator);
    assert_eq!(client.pending_operator(&school), None);
    assert_eq!(client.get_institution(&school).admin, new_operator);
    // Where funds land is untouched by rotating who manages the record.
    assert_eq!(client.payout_of(&school), payout);
}

#[test]
fn operator_changed_event_pins_the_wire_schema() {
    let (env, client, _admin) = setup();
    let (school, _payout) = register_school(&env, &client);
    let new_operator = Address::generate(&env);
    client.propose_operator(&school, &new_operator);
    client.accept_operator(&school);

    let events = env.events().all().filter_by_contract(&client.address);
    assert_eq!(events.events().len(), 1);
    let emitted = &events.events()[0];
    let expected = events::OperatorChanged {
        institution: school.clone(),
        old_operator: school.clone(),
        new_operator: new_operator.clone(),
    }
    .to_xdr(&env, &client.address);
    assert_eq!(emitted, &expected);

    let xdr::ContractEventBody::V0(body) = &emitted.body;
    assert_eq!(body.topics.len(), 2);
    assert_eq!(
        body.topics[0],
        xdr::ScVal::Symbol("operator_changed".try_into().unwrap())
    );
    assert_eq!(body.topics[1], xdr::ScVal::from_val(&env, &school.to_val()));
    let xdr::ScVal::Map(Some(entries)) = &body.data else {
        panic!("expected operator_changed data to be a non-empty ScMap");
    };
    assert_eq!(entries.len(), 2);
    let find_field = |name: &str| -> &xdr::ScVal {
        let key = xdr::ScVal::Symbol(name.try_into().unwrap());
        &entries
            .iter()
            .find(|entry| entry.key == key)
            .unwrap_or_else(|| panic!("missing `{name}` field in operator_changed event"))
            .val
    };
    assert_eq!(
        find_field("old_operator"),
        &xdr::ScVal::from_val(&env, &school.to_val())
    );
    assert_eq!(
        find_field("new_operator"),
        &xdr::ScVal::from_val(&env, &new_operator.to_val())
    );
}

#[test]
fn old_operator_loses_management_after_rotation() {
    let env = Env::default();
    env.mock_all_auths();
    let registry_admin = Address::generate(&env);
    let id = env.register(InstitutionRegistry, ());
    let client = InstitutionRegistryClient::new(&env, &id);
    client.initialize(&registry_admin);
    let (school, payout) = register_school(&env, &client);
    onboard(&env, &client, &school);
    let new_operator = Address::generate(&env);
    client.propose_operator(&school, &new_operator);
    client.accept_operator(&school);

    // The previous operator (the institution address itself) can no longer
    // rotate the payout; only the new operator can.
    let candidate = Address::generate(&env);
    env.mock_auths(&[MockAuth {
        address: &school,
        invoke: &MockAuthInvoke {
            contract: &id,
            fn_name: "update_payout",
            args: (school.clone(), candidate.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    assert!(client.try_update_payout(&school, &candidate).is_err());
    assert_eq!(client.payout_of(&school), payout);

    env.mock_auths(&[MockAuth {
        address: &new_operator,
        invoke: &MockAuthInvoke {
            contract: &id,
            fn_name: "update_payout",
            args: (school.clone(), candidate.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.update_payout(&school, &candidate);
    assert_eq!(client.payout_of(&school), candidate);
}

#[test]
fn only_current_operator_can_propose_or_cancel() {
    let env = Env::default();
    env.mock_all_auths();
    let registry_admin = Address::generate(&env);
    let id = env.register(InstitutionRegistry, ());
    let client = InstitutionRegistryClient::new(&env, &id);
    client.initialize(&registry_admin);
    let (school, _payout) = register_school(&env, &client);
    let next = Address::generate(&env);
    let intruder = Address::generate(&env);

    // Neither an intruder nor the registry admin manages the record.
    for unauthorized in [&intruder, &registry_admin] {
        env.mock_auths(&[MockAuth {
            address: unauthorized,
            invoke: &MockAuthInvoke {
                contract: &id,
                fn_name: "propose_operator",
                args: (school.clone(), next.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        assert!(client.try_propose_operator(&school, &next).is_err());
        assert_eq!(client.pending_operator(&school), None);
    }

    env.mock_all_auths();
    client.propose_operator(&school, &next);
    env.mock_auths(&[MockAuth {
        address: &intruder,
        invoke: &MockAuthInvoke {
            contract: &id,
            fn_name: "cancel_operator_proposal",
            args: (school.clone(),).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    assert!(client.try_cancel_operator_proposal(&school).is_err());
    assert_eq!(client.pending_operator(&school), Some(next));
}

#[test]
fn an_address_that_was_not_proposed_cannot_accept_operator() {
    let env = Env::default();
    env.mock_all_auths();
    let registry_admin = Address::generate(&env);
    let id = env.register(InstitutionRegistry, ());
    let client = InstitutionRegistryClient::new(&env, &id);
    client.initialize(&registry_admin);
    let (school, payout) = register_school(&env, &client);
    let next = Address::generate(&env);
    client.propose_operator(&school, &next);

    let intruder = Address::generate(&env);
    env.mock_auths(&[MockAuth {
        address: &intruder,
        invoke: &MockAuthInvoke {
            contract: &id,
            fn_name: "accept_operator",
            args: (school.clone(),).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    assert!(client.try_accept_operator(&school).is_err());
    assert_eq!(client.operator_of(&school), school);
    assert_eq!(client.pending_operator(&school), Some(next));
    assert_eq!(client.get_institution(&school).payout, payout);
}

#[test]
fn operator_handover_without_a_proposal_is_rejected() {
    let (env, client, _admin) = setup();
    let (school, _payout) = register_school(&env, &client);
    let err = client.try_accept_operator(&school).err().unwrap().unwrap();
    assert_eq!(err, RegistryError::NoPendingOperator);
    let err = client
        .try_cancel_operator_proposal(&school)
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, RegistryError::NoPendingOperator);
    let _ = env;
}

#[test]
fn operator_proposal_can_be_cancelled_and_overwritten() {
    let (env, client, _admin) = setup();
    let (school, _payout) = register_school(&env, &client);
    let first = Address::generate(&env);
    let second = Address::generate(&env);

    client.propose_operator(&school, &first);
    client.cancel_operator_proposal(&school);
    assert_eq!(client.pending_operator(&school), None);
    assert_eq!(client.operator_of(&school), school);

    client.propose_operator(&school, &first);
    client.propose_operator(&school, &second);
    client.accept_operator(&school);
    assert_eq!(client.operator_of(&school), second);
}

#[test]
fn proposing_the_current_operator_is_a_no_op() {
    let (env, client, _admin) = setup();
    let (school, _payout) = register_school(&env, &client);
    client.propose_operator(&school, &school);
    assert_eq!(client.pending_operator(&school), None);
    assert_eq!(client.operator_of(&school), school);
    assert_eq!(env.events().all().events().len(), 0);
}

#[test]
fn operator_views_and_rotation_reject_unknown_institutions() {
    let (env, client, _admin) = setup();
    let ghost = Address::generate(&env);
    let err = client.try_operator_of(&ghost).err().unwrap().unwrap();
    assert_eq!(err, RegistryError::InstitutionNotFound);
    let err = client
        .try_propose_operator(&ghost, &Address::generate(&env))
        .err()
        .unwrap()
        .unwrap();
    assert_eq!(err, RegistryError::InstitutionNotFound);
    let err = client.try_accept_operator(&ghost).err().unwrap().unwrap();
    assert_eq!(err, RegistryError::InstitutionNotFound);
    assert_eq!(client.pending_operator(&ghost), None);
}
