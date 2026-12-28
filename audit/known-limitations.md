# Known limitations and areas of concern

Two lists. **Limitations** are things we know about and accept for now; an
auditor does not need to rediscover them, but may tell us we are wrong to
accept them. **Areas of concern** are where we would most like expert
attention, ranked by how much we think could go wrong.

## Areas of concern (ranked)

### C1. An attested term past its window can be frozen
If an institution is suspended (or deactivates) *after* a term's dispute
window has closed but *before* anyone releases it:

- `release_term` traps, because `payout_of` errors for a non-`Verified` institution;
- `dispute_term` returns `DisputeWindowClosed`;
- `cancel_grant` returns `SettlementInFlight`, because the term is `Attested`;
- `resolve_dispute` needs a `Disputed` term.

The term, and every later term of the grant, stays locked until the registry
admin reinstates the institution, or, after a deactivation, until the
institution re-registers once its cooldown has passed and is verified again.
The escrow module docs say a suspended institution's term is unwound by
"sponsor disputes, admin refunds". That only works *inside* the window.
Scheduled grants do not have this gap (see invariant E16). Is a
sponsor-or-admin escape hatch warranted here, and what should it look like?

### C2. Unauthenticated `initialize` and the deploy-time race
Both contracts' `initialize` can be called by anyone, once. The deploy script
deploys and initialises in separate transactions, so someone watching the
network could initialise first, with their own admin and, for the escrow,
their own registry (which would then decide every payout). The mitigation
today is procedural: check `admin()` / `get_config()` after deployment and
redeploy if they are wrong. A `__constructor` would close the gap entirely.

### C3. Shared, pooled token balances
The escrow holds one balance per token across all grants in that token, and
assumes each `transfer` moves exactly the requested amount. Anything that
changes the escrow's balance from outside makes the pool insolvent for the
*last* grants to settle: SAC clawback, an issuer deauthorising the escrow's
trustline, a fee-on-transfer or rebasing token. Grants in different tokens are
isolated from each other.

### C4. Payout redirection by the institution key
`update_payout` takes effect immediately, at any status, and the escrow reads
the payout address at *release* time, not at attestation. A compromised
institution key can therefore redirect every term that becomes payable. There
is no delay and no notice beyond the `payout_updated` event.

### C5. Single-key admin roles with no rotation in the escrow
The escrow admin is fixed at `initialize`, and the escrow has no handover
function, unlike the registry. Losing that key means disputed terms can never
be resolved, and the grants behind them can never be cancelled. Neither admin
is required to be a multisig.

### C6. Dispute-window and timestamp arithmetic
`attest_term` computes `now + dispute_window` without an explicit check. With
`overflow-checks = true` an absurd window would make every attestation trap.
More realistically, there is no upper bound on the window, so a
misconfiguration could leave terms disputable for years. Scheduled unlock
times have no upper bound either. Both compare against ledger close time,
which can drift by seconds.

### C7. Scheduled grants trade verification for automation
A scheduled term is paid whether or not the student is still enrolled. The
sponsor's only lever is cancelling *before* each unlock. The exception in
`cancel_grant` (an unlocked term can be recovered if the institution is not
payable) also means a *temporary* suspension at the wrong moment lets the
sponsor claw back a term the institution would otherwise have received. We
think that is the right trade, so that funds cannot be stranded, but it is a
judgement call.

### C8. TTL and archival
Persistent entries are extended to about 90 days when touched (grants on every
read; terms only when written; schedules when read). The instance is extended
to about 60 days. Entries left untouched archive and must be restored before
use. Correctness then rests on the host assumption that archived entries never
read as absent ([scope.md](scope.md#host-assumptions)). In particular,
`ReregisterAfter` can be archived during a cooldown longer than 90 days, and it
must not quietly default to 0.

## Accepted limitations

### L1. Not upgradeable, not pausable
There is no upgrade path and no emergency stop. A bug is fixed by deploying
new contracts and migrating users. Funds in the old escrow can still be
settled or cancelled through its normal paths. This is deliberate: nobody
can change the code under escrowed funds.

### L2. Any token can back a grant
`create_grant` accepts any token contract. A sponsor who picks a malicious
token only harms grants in that token (C3). But a grant in a fake token looks
funded in the event log. Frontends and indexers should allowlist tokens before
showing a grant as "funded".

### L3. Attestation is self-interested
The institution both attests a term and receives its payment. The protocol
constrains this (the dispute window, sponsor disputes, registry suspension) but
does not remove it. See the escrow module docs.

### L4. Disputes depend on the escrow admin acting
A disputed term stays disputed until the admin resolves it. Nothing times out.
A sponsor can also dispute every attestation at no cost, which pushes every
term to the admin. There is no griefing deterrent.

### L5. Registration is permissionless
Anyone can create `Pending` records. They cost the registrant storage rent and
grow `count` and `list`, but they are never payable. Paging (`list`, max 100)
keeps reads bounded.

### L6. Deactivation cannot see escrowed grants
The registry does not know about the escrow, so `deactivate` does not check
whether grants are in flight. Terms that are attested but unreleased then fall
under C1. Scheduled grants unwind through cancellation.

### L7. Batch limits
`sweep` and `settleable` take at most 20 ids, and settle at most one term per
grant per call. A scheduled grant several unlocks behind needs several sweeps.
`prune` also takes at most 20 ids.

### L8. Events are the only history
`prune` is permissionless, so anyone can remove a finished grant's record. Its
views then return `GrantNotFound`.

Re-registration overwrites the institution record (`registered_at`, name,
payout). Prior state is recoverable only from events, so the event schema is a
compatibility surface. `resolve_dispute(release = true)` emits
`dispute_resolved` but not `term_released`, and indexers must count both.

### L9. `NotAdmin` (registry error 3) is unused
Admin checks fail through the host's auth error rather than this code. It is
kept so later codes do not shift.
