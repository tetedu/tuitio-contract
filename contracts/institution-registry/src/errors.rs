use soroban_sdk::contracterror;

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum RegistryError {
    /// `initialize` has already been called on this contract instance.
    AlreadyInitialized = 1,
    /// A public function was called before `initialize`.
    NotInitialized = 2,
    /// Caller is not the registry admin.
    NotAdmin = 3,
    /// No institution is registered under the supplied address.
    InstitutionNotFound = 4,
    /// An institution is already registered under the supplied address.
    InstitutionExists = 5,
    /// The institution is not in a state that allows this transition.
    InvalidStatus = 6,
    /// A supplied string field was empty or exceeded its maximum length.
    InvalidMetadata = 7,
    /// No administration handover is outstanding.
    NoPendingAdmin = 8,
    /// No operator handover is outstanding for the institution.
    NoPendingOperator = 9,
    /// No upgrade proposal is pending.
    NoPendingUpgrade = 10,
    /// The pending upgrade's timelock has not yet elapsed.
    UpgradeTimelockActive = 11,
    /// A deactivated institution tried to register again before its cooldown
    /// had elapsed.
    CooldownActive = 12,
    /// `set_cooldown` was given 0 or a value above `MAX_COOLDOWN`.
    InvalidCooldown = 13,
    /// No escrow has been configured to report attestation outcomes.
    EscrowNotSet = 14,
    /// The institution is not at the onboarding stage this call requires.
    InvalidOnboardingStage = 15,
    /// Onboarding has not reached the verification stage, so activation is
    /// refused.
    OnboardingIncomplete = 16,
}
