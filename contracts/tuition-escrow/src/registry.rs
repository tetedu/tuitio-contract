//! Client-side view of the `institution-registry` contract.
//!
//! Declared locally rather than importing the registry crate so the escrow
//! can be deployed against any registry implementing this interface.

use soroban_sdk::{contractclient, Address, Env};

#[contractclient(name = "RegistryClient")]
pub trait RegistryInterface {
    /// True only when the institution exists and is `Verified`.
    fn is_verified(env: Env, institution: Address) -> bool;

    /// Payout address of a `Verified` institution. Traps if the institution
    /// is unknown, `Pending`, or `Suspended`.
    fn payout_of(env: Env, institution: Address) -> Address;

    /// Operator key managing the institution's record, distinct from its
    /// payout address. Traps if the institution is unknown.
    fn operator_of(env: Env, institution: Address) -> Address;
    /// Records one attestation and whether it was timely. Escrow-only: the
    /// registry rejects any other caller.
    fn record_attestation(env: Env, institution: Address, timely: bool);

    /// Records that a sponsor disputed a term. Escrow-only.
    fn record_dispute(env: Env, institution: Address);

    /// Records that a dispute was resolved against the institution. Escrow-only.
    fn record_dispute_refunded(env: Env, institution: Address);

    /// Records that one of the institution's grants settled every term.
    /// Escrow-only.
    fn record_grant_completed(env: Env, institution: Address);
}
