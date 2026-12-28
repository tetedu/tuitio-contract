# Institution guide

You are a school or training provider that wants reliable, term-by-term
tuition payment from sponsors abroad.

## Getting registered

Registration is permissionless: any wallet can submit your institution's
details, starting as `Pending`. Registration is the first of four onboarding
stages, mirroring a KYB review:

1. **Application** — `register` records name, country and payout address.
2. **Documentation** — `submit_documentation` stores a 1–128 byte hash of your
   KYB pack (usually a SHA-256 digest). The documents themselves stay off-chain.
3. **Verification** — `begin_verification` puts the application in the registry
   admin's review queue.
4. **Activated** — the registry admin calls `verify` and you become
   **`Verified`**, which is what makes your institution payable.

Steps 1–3 are signed by your institution's admin address; only step 4 needs the
registry admin. Each step emits an event, and `onboarding_stage` reports where
an application currently sits. Contact the maintainer (temieehade@gmail.com)
for testnet verification.

If you are suspended later, reinstatement is a single `verify` call — the
onboarding stages are not repeated.

Your registration carries two addresses:

- **Admin address** — registered the institution, controls payout rotation.
- **Payout address** — the only address tuition can ever be sent to. It can
  be rotated with `update_payout`, signed by your admin address.

## Dispute contact metadata

Your institution can store an optional encrypted email hash and a
communication channel identifier with `update_contact`, signed by your admin
address. The registry and escrow events let a backend notify you during a
dispute without relying only on off-chain contact lists.

## Attesting terms

When a sponsor funds a grant naming your institution, the full amount sits
in escrow. After each academic term:

1. Open the grant (or use your institution dashboard) with the wallet that is
   your institution address.
2. Press **Attest term N**. This states the student completed the term.
3. A dispute window runs (7 days on testnet). If the sponsor does not object,
   the term's funds release to your payout address — automatically, without
   you chasing anyone.

You must attest terms **in order**. You cannot claim term 3 while term 2 is
unresolved.

## Delegating attestation

An institution can let a separate address attest on its behalf, for example an
auditor or academic registrar. Call `set_attester(institution, attester)` from
the institution address. While the delegation is active, only that delegate
can call `attest_term` for your grants.

The delegate has no other powers: it cannot cancel a grant, release or dispute
a term, or change your payout address. Revoke the delegation at any time with
`revoke_attester(institution)`, after which the institution attests directly
again.

## Disputes

A sponsor can dispute an attested term during the window. The term freezes
and the protocol admin decides: the term pays out, or it refunds to the
sponsor. Either way the grant moves on to the next term.

## Suspension

If the registry admin suspends your institution, new grants naming you are
rejected, and attested-but-unreleased terms cannot pay out until the dispute
is resolved. Suspension is reversible.
