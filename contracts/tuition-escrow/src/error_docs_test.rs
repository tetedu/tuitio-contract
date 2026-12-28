//! Keeps the published error reference in `docs/pages/contract-reference.md`
//! in step with the `contracterror` enums. Each variant must appear in its
//! table with its own code, so a renamed or renumbered error cannot ship with
//! stale documentation.

extern crate std;

use crate::EscrowError;
use institution_registry::RegistryError;

const DOC: &str = include_str!("../../../docs/pages/contract-reference.md");

fn escrow_code(err: EscrowError) -> u32 {
    match err {
        EscrowError::AlreadyInitialized => 1,
        EscrowError::NotInitialized => 2,
        EscrowError::GrantNotFound => 3,
        EscrowError::TermNotFound => 4,
        EscrowError::InstitutionNotVerified => 5,
        EscrowError::InvalidAmount => 6,
        EscrowError::InvalidTermCount => 7,
        EscrowError::GrantNotActive => 8,
        EscrowError::TermNotPending => 9,
        EscrowError::TermNotAttested => 10,
        EscrowError::TermNotDisputed => 11,
        EscrowError::OutOfOrderTerm => 12,
        EscrowError::DisputeWindowOpen => 13,
        EscrowError::DisputeWindowClosed => 14,
        EscrowError::Overflow => 15,
        EscrowError::SettlementInFlight => 16,
        EscrowError::InvalidDisputeWindow => 17,
        EscrowError::BatchTooLarge => 18,
    }
}

fn registry_code(err: RegistryError) -> u32 {
    match err {
        RegistryError::AlreadyInitialized => 1,
        RegistryError::NotInitialized => 2,
        RegistryError::NotAdmin => 3,
        RegistryError::InstitutionNotFound => 4,
        RegistryError::InstitutionExists => 5,
        RegistryError::InvalidStatus => 6,
        RegistryError::InvalidMetadata => 7,
        RegistryError::NoPendingAdmin => 8,
    }
}

fn assert_documented(code: u32, name: &str) {
    let row = std::format!("| {code} | `{name}` |");
    assert!(
        DOC.contains(&row),
        "docs/pages/contract-reference.md is missing the error row {row}"
    );
}

#[test]
fn escrow_errors_are_documented() {
    let variants = [
        EscrowError::AlreadyInitialized,
        EscrowError::NotInitialized,
        EscrowError::GrantNotFound,
        EscrowError::TermNotFound,
        EscrowError::InstitutionNotVerified,
        EscrowError::InvalidAmount,
        EscrowError::InvalidTermCount,
        EscrowError::GrantNotActive,
        EscrowError::TermNotPending,
        EscrowError::TermNotAttested,
        EscrowError::TermNotDisputed,
        EscrowError::OutOfOrderTerm,
        EscrowError::DisputeWindowOpen,
        EscrowError::DisputeWindowClosed,
        EscrowError::Overflow,
        EscrowError::SettlementInFlight,
        EscrowError::InvalidDisputeWindow,
        EscrowError::BatchTooLarge,
    ];

    for err in variants {
        let code = escrow_code(err);
        assert_eq!(code, err as u32, "code mismatch for {err:?}");
        assert_documented(code, &std::format!("{err:?}"));
    }
}

#[test]
fn registry_errors_are_documented() {
    let variants = [
        RegistryError::AlreadyInitialized,
        RegistryError::NotInitialized,
        RegistryError::NotAdmin,
        RegistryError::InstitutionNotFound,
        RegistryError::InstitutionExists,
        RegistryError::InvalidStatus,
        RegistryError::InvalidMetadata,
        RegistryError::NoPendingAdmin,
    ];

    for err in variants {
        let code = registry_code(err);
        assert_eq!(code, err as u32, "code mismatch for {err:?}");
        assert_documented(code, &std::format!("{err:?}"));
    }
}
