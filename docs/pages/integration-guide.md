# Integration guide

How to call the Tuitio contracts from a frontend (JavaScript,
`@stellar/stellar-sdk`) and from a backend (Go, `github.com/stellar/go` over
Soroban JSON-RPC). It walks through the four calls most integrations need:
**creating a grant**, **funding it**, **attesting terms**, and **sweeping**.
It also covers reads, transaction simulation and error handling.

The [contract reference](contract-reference.md) lists every entrypoint. This
page is about calling them.

## Before you start

| You need | Testnet value |
|---|---|
| RPC endpoint | `https://soroban-testnet.stellar.org` |
| Network passphrase | `Test SDF Network ; September 2015` |
| `institution-registry` | `CCTZVSPMIYEA4X2Z6UP5IPIO2HBIZWHLV37OUDBV32YUCP64JNIPBCPO` |
| `tuition-escrow` | `CDPGTHO2O7LTURTJF7L7ZZZTZCXPNABAPGVRDMBYIJ737R6O3DOPWJ34` |
| Token (wrapped XLM, 7 decimals) | `CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC` |

The current values are always in
[`deployments/testnet.json`](../../deployments/testnet.json). Read the IDs from
configuration, never hard-code them. The contracts are not upgradeable, so a
new release means new IDs.

> **Version note.** `create_scheduled_grant`, `get_schedule`, `deactivate`,
> `set_cooldown`, `cooldown` and `reregister_after` exist only in builds that
> contain them. Check that the deployment you target has them before calling
> them; on an older deployment they fail with "function not found".

## How every call works

Every Soroban interaction follows the same pipeline. Both SDKs below just
wrap it.

```
build tx ─▶ simulateTransaction ─▶ assemble ─▶ sign ─▶ sendTransaction ─▶ poll getTransaction
              │                       │
              │ return value,         └─ attach resource footprint, auth entries
              │ resource cost,           and resource fee from the simulation
              │ contract error
              ▼
        reads stop here (free, no signature)
```

- **Reads are simulations.** `get_grant`, `get_terms`, `locked_amount`,
  `settleable`, `is_verified`, and so on are never submitted. You simulate them
  and decode the return value. No fee and no signature are needed; the source
  account only has to exist.
- **Writes must be simulated first.** Simulation computes the storage
  footprint and resource fee the network requires, and returns the auth
  entries the transaction must carry. It also runs the contract, so a call
  that would fail (for example `DisputeWindowOpen`) fails here, before the user
  signs anything.
- **Authorisation.** Each write needs a signature from a specific party: the
  sponsor for `create_grant`, the institution for `attest_term`, the escrow
  admin for `resolve_dispute`. The simplest setup is to make that party the
  transaction's *source account*. Its envelope signature then covers
  `require_auth`, including the token transfer inside `create_grant`, and the
  simulated auth entries can be attached unchanged. `release_term`, `sweep` and
  every read need no authorisation, so any funded account can submit them.

### Type mapping

| Contract type | JavaScript (`nativeToScVal` / typed client) | Go (`xdr.ScVal`) |
|---|---|---|
| `u32` (term index, term count) | `number`, `{ type: "u32" }` | `ScvU32` |
| `u64` (grant id, timestamps) | `bigint`, `{ type: "u64" }` | `ScvU64` |
| `i128` (amounts) | `bigint`, `{ type: "i128" }` | `ScvI128` (`Int128Parts{Hi, Lo}`) |
| `Address` | `string` (`G…` / `C…`), `{ type: "address" }` | `ScvAddress` |
| `bool` | `boolean` | `ScvBool` |
| `Vec<u64>` | `bigint[]` | `ScvVec` of `ScvU64` |
| `String` | `string` | `ScvString` |
| `Option<T>` | `T \| undefined` | `ScvVoid` or the value |

Amounts are integers in the token's smallest unit. With 7 decimals,
`50_0000000n` is 50 tokens. Never pass floating-point numbers.

---

## JavaScript (`@stellar/stellar-sdk` ≥ 17)

```bash
npm install @stellar/stellar-sdk
```

### Option A: typed `contract.Client` (what tuitio-frontend uses)

`contract.Client.from` downloads the contract's interface from the chain and
gives you a method per entrypoint. Each method simulates immediately and
returns an `AssembledTransaction`.

```ts
import { contract, Keypair, Networks } from "@stellar/stellar-sdk";

const RPC_URL = process.env.RPC_URL!;              // https://soroban-testnet.stellar.org
const ESCROW_ID = process.env.ESCROW_CONTRACT!;
const TOKEN_ID = process.env.TOKEN_CONTRACT!;

// In a browser, pass Freighter's signTransaction instead (see tuitio-frontend
// lib/contracts.ts). basicNodeSigner is for scripts and servers.
function escrowFor(keypair: Keypair) {
  const { signTransaction } = contract.basicNodeSigner(keypair, Networks.TESTNET);
  return contract.Client.from({
    contractId: ESCROW_ID,
    networkPassphrase: Networks.TESTNET,
    rpcUrl: RPC_URL,
    publicKey: keypair.publicKey(),
    signTransaction,
  });
}
```

#### 1. Create and fund a grant (sponsor)

There is no separate "fund" call. `create_grant` moves the whole commitment,
`term_amount × terms_total`, from the sponsor to the escrow in the same
transaction that creates the grant. A grant therefore never exists without its
funds. The sponsor must hold that much of the token beforehand (and, for a
classic asset, have a trustline). No token `approve` step is needed: the
sponsor's signature authorises the transfer directly.

```ts
const sponsor = Keypair.fromSecret(process.env.SPONSOR_SECRET!);
const escrow = await escrowFor(sponsor);

const tx = await escrow.create_grant({
  sponsor: sponsor.publicKey(),
  beneficiary: "GASR6NC63LZVXH6UND2HAUVGIJPXYC7ZTTG453ACJDXD3CXU37GYTMA4",
  institution: "GBSHG7BPNWLUQFM26QXI3ZDCOFPG5SSG4THHQRCAXQSPLTDBT7DEQ7XO",
  token_id: TOKEN_ID,
  term_amount: 50_0000000n,   // 50 tokens per term
  terms_total: 4,
});

// `tx.result` is the simulated return value, i.e. the grant id the call
// *would* return. Treat it as a preview: another grant may land first.
const sent = await tx.signAndSend();
const grantId = unwrap(sent.result);  // authoritative id, from the confirmed tx
```

A **scheduled grant** (monthly stipend, no attestation) has the same shape,
with unlock timestamps in place of `terms_total`:

```ts
const now = BigInt(Math.floor(Date.now() / 1000));
const MONTH = 30n * 24n * 60n * 60n;
const tx = await escrow.create_scheduled_grant({
  sponsor: sponsor.publicKey(),
  beneficiary, institution, token_id: TOKEN_ID,
  term_amount: 50_0000000n,
  unlock_times: [now + MONTH, now + 2n * MONTH, now + 3n * MONTH],
});
await tx.signAndSend();
```

Unlock times are compared with the *ledger* timestamp, which can differ from
the client clock by a few seconds. Leave a margin if the first unlock is
"now", or the call fails with `InvalidSchedule`.

#### 2. Attest a term (institution)

```ts
const school = Keypair.fromSecret(process.env.SCHOOL_SECRET!);
const escrowAsSchool = await escrowFor(school);

const tx = await escrowAsSchool.attest_term({ grant_id: grantId, term_index: 0 });
await tx.signAndSend();
```

Only the grant's next term (`grant.next_term`) can be attested. Read the grant
first rather than tracking the index on the client.

#### 3. Sweep due terms (anyone: a keeper, the backend, a cron job)

```ts
const keeper = Keypair.fromSecret(process.env.KEEPER_SECRET!);
const escrowAsKeeper = await escrowFor(keeper);

// Read-only pre-filter: which of these would actually settle right now?
const candidates = [0n, 1n, 2n, 7n];
const due = unwrap((await escrowAsKeeper.settleable({ grant_ids: candidates })).result);

if (due.length > 0) {
  const tx = await escrowAsKeeper.sweep({ grant_ids: due });
  const released = unwrap((await tx.signAndSend()).result);
  console.log(`released ${released} term(s)`);
}
```

`sweep` and `settleable` accept at most 20 ids. Larger batches fail with
`BatchTooLarge`.

#### 4. Read state

```ts
// A read-only client needs no key: without `publicKey`, the SDK simulates
// from a placeholder source account and never signs.
const reader = await contract.Client.from({
  contractId: ESCROW_ID,
  networkPassphrase: Networks.TESTNET,
  rpcUrl: RPC_URL,
});

const grant  = unwrap((await reader.get_grant({ grant_id: grantId })).result);
const terms  = unwrap((await reader.get_terms({ grant_id: grantId })).result);
const locked = unwrap((await reader.locked_amount({ grant_id: grantId })).result);
```

Reads never call `signAndSend`. The simulated `result` is the answer.

### Option B: plain RPC, no client

Use this where you don't want to download the contract interface at runtime,
or need full control over fees and submission.

```ts
import {
  BASE_FEE, Contract, Keypair, Networks, TransactionBuilder,
  nativeToScVal, rpc, scValToNative, xdr,
} from "@stellar/stellar-sdk";

const server = new rpc.Server(RPC_URL);
const escrow = new Contract(ESCROW_ID);

async function invoke(signer: Keypair, method: string, ...args: xdr.ScVal[]) {
  const source = await server.getAccount(signer.publicKey());
  let tx = new TransactionBuilder(source, { fee: BASE_FEE, networkPassphrase: Networks.TESTNET })
    .addOperation(escrow.call(method, ...args))
    .setTimeout(60)
    .build();

  // 1. Simulate. A contract error surfaces here, before anything is signed.
  const sim = await server.simulateTransaction(tx);
  if (rpc.Api.isSimulationError(sim)) throw toTuitioError(sim.error);

  // 2. Assemble: attach footprint, auth entries and resource fee.
  tx = rpc.assembleTransaction(tx, sim).build();

  // 3. Sign and send.
  tx.sign(signer);
  const sent = await server.sendTransaction(tx);
  if (sent.status === "ERROR") throw new Error(`rejected: ${sent.errorResult?.toXDR("base64")}`);

  // 4. Poll until the transaction is in a ledger.
  for (let i = 0; i < 30; i++) {
    const res = await server.getTransaction(sent.hash);
    if (res.status === rpc.Api.GetTransactionStatus.SUCCESS) {
      return res.returnValue ? scValToNative(res.returnValue) : undefined;
    }
    if (res.status === rpc.Api.GetTransactionStatus.FAILED) {
      throw new Error(`transaction ${sent.hash} failed`);
    }
    await new Promise((r) => setTimeout(r, 1000));
  }
  throw new Error(`transaction ${sent.hash} not confirmed in time`);
}

// create_grant
const grantId: bigint = await invoke(sponsor, "create_grant",
  nativeToScVal(sponsor.publicKey(), { type: "address" }),
  nativeToScVal(beneficiary, { type: "address" }),
  nativeToScVal(institution, { type: "address" }),
  nativeToScVal(TOKEN_ID, { type: "address" }),
  nativeToScVal(50_0000000n, { type: "i128" }),
  nativeToScVal(4, { type: "u32" }),
);

// attest_term
await invoke(school, "attest_term",
  nativeToScVal(grantId, { type: "u64" }),
  nativeToScVal(0, { type: "u32" }),
);

// sweep
const ids = xdr.ScVal.scvVec([0n, 1n, 2n].map((id) => nativeToScVal(id, { type: "u64" })));
const released: number = await invoke(keeper, "sweep", ids);
```

For a read, stop after step 1 and decode `sim.result?.retval` with
`scValToNative`.

### Handling errors in JavaScript

Contract errors reach the client as `Error(Contract, #N)`, where `N` is the
code from the [error tables](#error-reference). Depending on the path, that
text appears in a thrown error's message, in `sim.error`, or inside an `Err`
value from the typed client. One helper can cover all three:

```ts
const ESCROW_ERRORS: Record<number, string> = {
  1: "AlreadyInitialized", 2: "NotInitialized", 3: "GrantNotFound", 4: "TermNotFound",
  5: "InstitutionNotVerified", 6: "InvalidAmount", 7: "InvalidTermCount", 8: "GrantNotActive",
  9: "TermNotPending", 10: "TermNotAttested", 11: "TermNotDisputed", 12: "OutOfOrderTerm",
  13: "DisputeWindowOpen", 14: "DisputeWindowClosed", 15: "Overflow", 16: "SettlementInFlight",
  17: "InvalidDisputeWindow", 18: "BatchTooLarge", 19: "InvalidSchedule", 20: "TermLocked",
  21: "ScheduledGrant",
};

export class TuitioError extends Error {
  constructor(public code: number, public name: string, public raw: string) {
    super(`${name} (#${code})`);
  }
}

export function toTuitioError(raw: unknown): Error {
  const text = typeof raw === "string" ? raw : (raw as Error)?.message ?? String(raw);
  const m = /Error\(Contract, #(\d+)\)/.exec(text);
  if (!m) return raw instanceof Error ? raw : new Error(text);
  const code = Number(m[1]);
  return new TuitioError(code, ESCROW_ERRORS[code] ?? "Unknown", text);
}

/** Unwraps a typed-client result, which may be a plain value or an Ok/Err. */
export function unwrap<T>(value: T | contract.Result<T>): T {
  const r = value as contract.Result<T>;
  if (r && typeof (r as any).isErr === "function") {
    if (r.isErr()) throw toTuitioError(r.unwrapErr().message);
    return r.unwrap();
  }
  return value as T;
}
```

The error codes overlap between the two contracts: `#4` is `TermNotFound`
from the escrow but `InstitutionNotFound` from the registry. Map a code using
the contract you called. Errors that are not contract errors also occur, such
as an auth failure (`Error(Auth, …)`), a trap inside a cross-contract call
(`release_term` on a suspended institution), or running out of budget. Show
those as generic failures.

---

## Go (`github.com/stellar/go` + Soroban JSON-RPC)

tuitio-backend talks to Soroban RPC with plain JSON-RPC over `net/http`, and
builds transactions with `txnbuild` and `xdr` from `github.com/stellar/go`.
See `internal/rpc/client.go` (events) and `internal/chain/reader.go` (reads).
The snippets below follow the same approach and add what the backend does not
do yet: signing and submitting writes. That is what a keeper calling `sweep`
needs.

### Shared helpers

```go
package tuitio

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"regexp"
	"strconv"
	"time"

	"github.com/stellar/go/keypair"
	"github.com/stellar/go/network"
	"github.com/stellar/go/strkey"
	"github.com/stellar/go/txnbuild"
	"github.com/stellar/go/xdr"
)

type Client struct {
	URL        string // Soroban RPC endpoint
	Passphrase string // network.TestNetworkPassphrase on testnet
	HTTP       *http.Client
}

func NewClient(url string) *Client {
	return &Client{URL: url, Passphrase: network.TestNetworkPassphrase,
		HTTP: &http.Client{Timeout: 30 * time.Second}}
}

// call performs one JSON-RPC request and decodes its result into out.
func (c *Client) call(ctx context.Context, method string, params, out any) error {
	body, err := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
	if err != nil {
		return err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, c.URL, bytes.NewReader(body))
	if err != nil {
		return err
	}
	req.Header.Set("Content-Type", "application/json")
	resp, err := c.HTTP.Do(req)
	if err != nil {
		return fmt.Errorf("%s: %w", method, err)
	}
	defer resp.Body.Close()

	var env struct {
		Result json.RawMessage `json:"result"`
		Error  *struct {
			Code    int    `json:"code"`
			Message string `json:"message"`
		} `json:"error"`
	}
	if err := json.NewDecoder(resp.Body).Decode(&env); err != nil {
		return fmt.Errorf("%s: decode: %w", method, err)
	}
	if env.Error != nil {
		return fmt.Errorf("%s: rpc error %d: %s", method, env.Error.Code, env.Error.Message)
	}
	return json.Unmarshal(env.Result, out)
}

// ----- argument encoding ----------------------------------------------------

func U32(n uint32) xdr.ScVal { v := xdr.Uint32(n); return xdr.ScVal{Type: xdr.ScValTypeScvU32, U32: &v} }
func U64(n uint64) xdr.ScVal { v := xdr.Uint64(n); return xdr.ScVal{Type: xdr.ScValTypeScvU64, U64: &v} }
func Bool(b bool) xdr.ScVal  { return xdr.ScVal{Type: xdr.ScValTypeScvBool, B: &b} }

// I128 encodes a non-negative or negative int64 as an i128 (sign-extended).
func I128(n int64) xdr.ScVal {
	hi := xdr.Int64(0)
	if n < 0 {
		hi = -1
	}
	parts := xdr.Int128Parts{Hi: hi, Lo: xdr.Uint64(uint64(n))}
	return xdr.ScVal{Type: xdr.ScValTypeScvI128, I128: &parts}
}

func U64Vec(ids []uint64) xdr.ScVal {
	items := make(xdr.ScVec, len(ids))
	for i, id := range ids {
		items[i] = U64(id)
	}
	vec := &items
	return xdr.ScVal{Type: xdr.ScValTypeScvVec, Vec: &vec}
}

// Addr encodes a G… account or C… contract strkey.
func Addr(s string) (xdr.ScVal, error) {
	var sa xdr.ScAddress
	switch {
	case strkey.IsValidEd25519PublicKey(s):
		aid, err := xdr.AddressToAccountId(s)
		if err != nil {
			return xdr.ScVal{}, err
		}
		sa = xdr.ScAddress{Type: xdr.ScAddressTypeScAddressTypeAccount, AccountId: &aid}
	default:
		raw, err := strkey.Decode(strkey.VersionByteContract, s)
		if err != nil {
			return xdr.ScVal{}, fmt.Errorf("address %q: %w", s, err)
		}
		var id xdr.ContractId
		copy(id[:], raw)
		sa = xdr.ScAddress{Type: xdr.ScAddressTypeScAddressTypeContract, ContractId: &id}
	}
	return xdr.ScVal{Type: xdr.ScValTypeScvAddress, Address: &sa}, nil
}

func invokeOp(contractID, fn, source string, args []xdr.ScVal) (*txnbuild.InvokeHostFunction, error) {
	c, err := Addr(contractID)
	if err != nil {
		return nil, err
	}
	if args == nil {
		args = []xdr.ScVal{}
	}
	return &txnbuild.InvokeHostFunction{
		HostFunction: xdr.HostFunction{
			Type: xdr.HostFunctionTypeHostFunctionTypeInvokeContract,
			InvokeContract: &xdr.InvokeContractArgs{
				ContractAddress: *c.Address,
				FunctionName:    xdr.ScSymbol(fn),
				Args:            args,
			},
		},
		SourceAccount: source,
	}, nil
}
```

### Simulation and contract errors

```go
type simulation struct {
	TransactionData string `json:"transactionData"`
	MinResourceFee  string `json:"minResourceFee"`
	Error           string `json:"error"`
	Results         []struct {
		XDR  string   `json:"xdr"`
		Auth []string `json:"auth"`
	} `json:"results"`
	RestorePreamble *struct {
		TransactionData string `json:"transactionData"`
		MinResourceFee  string `json:"minResourceFee"`
	} `json:"restorePreamble"`
}

// ContractError is a typed contract error: Error(Contract, #Code).
type ContractError struct {
	Code   uint32
	Detail string
}

func (e *ContractError) Error() string { return fmt.Sprintf("contract error #%d", e.Code) }

var contractErrRe = regexp.MustCompile(`Error\(Contract, #(\d+)\)`)

func asContractError(detail string) error {
	if m := contractErrRe.FindStringSubmatch(detail); m != nil {
		code, _ := strconv.ParseUint(m[1], 10, 32)
		return &ContractError{Code: uint32(code), Detail: detail}
	}
	return errors.New(detail) // auth failure, trap, budget, ...
}

func (c *Client) simulate(ctx context.Context, tx *txnbuild.Transaction) (*simulation, error) {
	envelope, err := tx.Base64()
	if err != nil {
		return nil, err
	}
	var sim simulation
	if err := c.call(ctx, "simulateTransaction", map[string]string{"transaction": envelope}, &sim); err != nil {
		return nil, err
	}
	if sim.Error != "" {
		return nil, asContractError(sim.Error)
	}
	if sim.RestorePreamble != nil {
		// A ledger entry this call touches has been archived. Recent RPCs
		// restore automatically on submit; older ones need a separate
		// RestoreFootprint transaction first.
		return nil, errors.New("archived state must be restored before this call")
	}
	return &sim, nil
}
```

### Reads (no key, no fee)

The same approach as `chain.Reader.Call` in tuitio-backend. The source only
has to be an existing account, and its sequence number does not matter.

```go
func (c *Client) Read(ctx context.Context, source, contractID, fn string, args ...xdr.ScVal) (xdr.ScVal, error) {
	op, err := invokeOp(contractID, fn, source, args)
	if err != nil {
		return xdr.ScVal{}, err
	}
	acct := txnbuild.NewSimpleAccount(source, 0)
	tx, err := txnbuild.NewTransaction(txnbuild.TransactionParams{
		SourceAccount: &acct, IncrementSequenceNum: true,
		Operations: []txnbuild.Operation{op}, BaseFee: txnbuild.MinBaseFee,
		Preconditions: txnbuild.Preconditions{TimeBounds: txnbuild.NewInfiniteTimeout()},
	})
	if err != nil {
		return xdr.ScVal{}, err
	}
	sim, err := c.simulate(ctx, tx)
	if err != nil {
		return xdr.ScVal{}, err
	}
	var out xdr.ScVal
	err = xdr.SafeUnmarshalBase64(sim.Results[0].XDR, &out)
	return out, err
}

// Example: which grants would a sweep settle right now?
//   v, err := c.Read(ctx, keeperAddr, escrowID, "settleable", U64Vec([]uint64{0, 1, 2}))
```

Decode return values with the helpers in tuitio-backend
`internal/chain/scval.go` (`Field`, `U32`, `U64`, `I128`, `Address`, …).

### Writes: build, simulate, assemble, sign, send, poll

```go
// sequence fetches the account's current sequence number over RPC.
func (c *Client) sequence(ctx context.Context, address string) (int64, error) {
	aid, err := xdr.AddressToAccountId(address)
	if err != nil {
		return 0, err
	}
	key := xdr.LedgerKey{Type: xdr.LedgerEntryTypeAccount, Account: &xdr.LedgerKeyAccount{AccountId: aid}}
	k64, err := xdr.MarshalBase64(key)
	if err != nil {
		return 0, err
	}
	var res struct {
		Entries []struct {
			XDR string `json:"xdr"`
		} `json:"entries"`
	}
	if err := c.call(ctx, "getLedgerEntries", map[string]any{"keys": []string{k64}}, &res); err != nil {
		return 0, err
	}
	if len(res.Entries) == 0 {
		return 0, fmt.Errorf("account %s does not exist", address)
	}
	var data xdr.LedgerEntryData
	if err := xdr.SafeUnmarshalBase64(res.Entries[0].XDR, &data); err != nil {
		return 0, err
	}
	return int64(data.Account.SeqNum), nil
}

// Invoke submits a contract call signed by signer, who is also the transaction
// source and so authorises any require_auth on its own address. It returns
// the confirmed transaction's metadata, from which the return value can be read.
func (c *Client) Invoke(ctx context.Context, signer *keypair.Full, contractID, fn string, args ...xdr.ScVal) (string, error) {
	source := signer.Address()
	op, err := invokeOp(contractID, fn, source, args)
	if err != nil {
		return "", err
	}
	seq, err := c.sequence(ctx, source)
	if err != nil {
		return "", err
	}
	// Build from a fresh account each time: IncrementSequenceNum mutates it.
	build := func(fee int64) (*txnbuild.Transaction, error) {
		acct := txnbuild.NewSimpleAccount(source, seq)
		return txnbuild.NewTransaction(txnbuild.TransactionParams{
			SourceAccount: &acct, IncrementSequenceNum: true,
			Operations: []txnbuild.Operation{op}, BaseFee: fee,
			Preconditions: txnbuild.Preconditions{TimeBounds: txnbuild.NewTimeout(120)},
		})
	}

	// 1. Simulate. Contract errors (e.g. DisputeWindowOpen) surface here.
	draft, err := build(txnbuild.MinBaseFee)
	if err != nil {
		return "", err
	}
	sim, err := c.simulate(ctx, draft)
	if err != nil {
		return "", err
	}

	// 2. Assemble: footprint + resources, auth entries, resource fee.
	var sorobanData xdr.SorobanTransactionData
	if err := xdr.SafeUnmarshalBase64(sim.TransactionData, &sorobanData); err != nil {
		return "", err
	}
	op.Ext = xdr.TransactionExt{V: 1, SorobanData: &sorobanData}
	op.Auth = nil
	for _, a := range sim.Results[0].Auth {
		var entry xdr.SorobanAuthorizationEntry
		if err := xdr.SafeUnmarshalBase64(a, &entry); err != nil {
			return "", err
		}
		op.Auth = append(op.Auth, entry)
	}
	resourceFee, err := strconv.ParseInt(sim.MinResourceFee, 10, 64)
	if err != nil {
		return "", err
	}
	tx, err := build(txnbuild.MinBaseFee + resourceFee)
	if err != nil {
		return "", err
	}

	// 3. Sign and send.
	if tx, err = tx.Sign(c.Passphrase, signer); err != nil {
		return "", err
	}
	envelope, err := tx.Base64()
	if err != nil {
		return "", err
	}
	var sent struct {
		Status         string `json:"status"` // PENDING | DUPLICATE | TRY_AGAIN_LATER | ERROR
		Hash           string `json:"hash"`
		ErrorResultXdr string `json:"errorResultXdr"`
	}
	if err := c.call(ctx, "sendTransaction", map[string]string{"transaction": envelope}, &sent); err != nil {
		return "", err
	}
	switch sent.Status {
	case "PENDING", "DUPLICATE":
	case "TRY_AGAIN_LATER":
		return "", errors.New("RPC is congested; resubmit")
	default:
		return "", fmt.Errorf("rejected (%s): %s", sent.Status, sent.ErrorResultXdr)
	}

	// 4. Poll for the result.
	for i := 0; i < 30; i++ {
		var got struct {
			Status        string `json:"status"` // SUCCESS | FAILED | NOT_FOUND
			ResultXdr     string `json:"resultXdr"`
			ResultMetaXdr string `json:"resultMetaXdr"`
		}
		if err := c.call(ctx, "getTransaction", map[string]string{"hash": sent.Hash}, &got); err != nil {
			return "", err
		}
		switch got.Status {
		case "SUCCESS":
			return got.ResultMetaXdr, nil
		case "FAILED":
			return "", fmt.Errorf("transaction %s failed: %s", sent.Hash, got.ResultXdr)
		}
		select {
		case <-ctx.Done():
			return "", ctx.Err()
		case <-time.After(time.Second):
		}
	}
	return "", fmt.Errorf("transaction %s not confirmed in time", sent.Hash)
}
```

### The four calls from Go

```go
c := NewClient("https://soroban-testnet.stellar.org")

// 1. Create + fund a grant: signed by the sponsor, which is the tx source.
sponsor := keypair.MustParseFull(os.Getenv("SPONSOR_SECRET"))
sp, _ := Addr(sponsor.Address())
ben, _ := Addr(beneficiary)
inst, _ := Addr(institution)
tok, _ := Addr(tokenID)
meta, err := c.Invoke(ctx, sponsor, escrowID, "create_grant",
	sp, ben, inst, tok, I128(50_0000000), U32(4))

// 2. Attest term 0: signed by the institution.
school := keypair.MustParseFull(os.Getenv("SCHOOL_SECRET"))
_, err = c.Invoke(ctx, school, escrowID, "attest_term", U64(grantID), U32(0))

// 3. Sweep: any funded key. Pre-filter with settleable so the batch only
//    contains grants that will actually settle.
keeper := keypair.MustParseFull(os.Getenv("KEEPER_SECRET"))
due, err := c.Read(ctx, keeper.Address(), escrowID, "settleable", U64Vec(candidates))
// ...decode `due` into []uint64, then:
_, err = c.Invoke(ctx, keeper, escrowID, "sweep", U64Vec(dueIDs))

// 4. A contract error comes back typed:
var ce *ContractError
if errors.As(err, &ce) && ce.Code == 13 { // DisputeWindowOpen
	// not due yet, so try again after release_after
}
```

**Reading the return value of a write** (such as the id from `create_grant`):
it is in the confirmed transaction's metadata. Decode `resultMetaXdr` as
`xdr.TransactionMeta` and read `SorobanMeta.ReturnValue` from the `V3` or `V4`
arm, whichever the network produces (V4 arrived with protocol 23; make sure
your `stellar/go` version knows it). The other option is to read the
`grant_created` event, which carries `grant_id` as its first topic. That is
what the indexer does. The value in the *simulation* is only a preview.

**Authorising for someone else.** `Invoke` assumes the signer is the party
whose `require_auth` runs. If you submit on behalf of another address (for
example, a backend paying fees for a sponsor), the simulated auth entries have
address credentials and must be signed by that address before you assemble.
In JavaScript that is `authorizeEntry` or the client's `signAuthEntries`. In
Go you sign the `HashIdPreimageSorobanAuthorization` yourself. Most
integrations should avoid this and let each party submit its own calls.

---

## Transaction simulation in practice

- **Pre-flight every user action.** Simulate before prompting a wallet. If
  simulation returns `DisputeWindowOpen`, `TermLocked`, `OutOfOrderTerm` or
  `SettlementInFlight`, show the reason and don't open the signing dialog.
- **Use views to avoid wasted transactions.** `settleable` before `sweep`;
  `get_grant().next_term` before `attest_term`; `get_terms()` for one-call
  timelines; `get_schedule()` to render a stipend calendar;
  `registry.is_verified()` before offering an institution in a picker.
- **Time-dependent results go stale.** A simulation runs against the ledger as
  of the latest ledger close. A term that is one second from unlocking
  simulates as `TermLocked` and succeeds a ledger later. Keepers should simply
  retry on the next tick.
- **Resource fees are estimates.** They can shift between simulation and
  inclusion, for example when a `sweep` batch's grants change state in
  between. If a transaction fails for insufficient resources, simulate again
  and resubmit; don't reuse the old footprint.
- **Archived state.** Grant and term entries are long-lived but not permanent.
  An entry left untouched for months can be archived. Simulation then reports
  a `restorePreamble`. Current RPC versions restore automatically when you
  submit; older ones need a `RestoreFootprint` transaction first.

## Error reference

### tuition-escrow

| # | Name | Typical cause | What a client should do |
|---|---|---|---|
| 1 | AlreadyInitialized | `initialize` called twice | Deployment bug |
| 2 | NotInitialized | Wrong contract ID, or not initialised | Check configuration |
| 3 | GrantNotFound | Unknown `grant_id` | Refresh from the indexer |
| 4 | TermNotFound | `term_index ≥ terms_total` | Use `get_grant().terms_total` |
| 5 | InstitutionNotVerified | Institution is pending, suspended, deactivated or unknown | Hide it from grant creation |
| 6 | InvalidAmount | `term_amount ≤ 0` | Validate the input |
| 7 | InvalidTermCount | `terms_total = 0` | Validate the input |
| 8 | GrantNotActive | Grant completed or cancelled | Refresh state |
| 9 | TermNotPending | Term already attested | Refresh state |
| 10 | TermNotAttested | Releasing or disputing an unattested term | Wait for attestation |
| 11 | TermNotDisputed | Resolving a term that is not disputed | Refresh state |
| 12 | OutOfOrderTerm | Not the grant's `next_term` | Use `get_grant().next_term` |
| 13 | DisputeWindowOpen | Release before `release_after` | Retry after `release_after` |
| 14 | DisputeWindowClosed | Dispute after `release_after` | Too late to dispute |
| 15 | Overflow | `term_amount × terms` overflows | Validate the input |
| 16 | SettlementInFlight | Cancel while a claim is open or a scheduled term has unlocked | Resolve or release first |
| 17 | InvalidDisputeWindow | Zero window at `initialize` | Deployment bug |
| 18 | BatchTooLarge | More than 20 ids to `sweep`/`settleable`/`prune` | Split the batch |
| 19 | InvalidSchedule | Schedule empty, too long, unordered, or in the past | Validate the schedule |
| 20 | TermLocked | Scheduled term before its unlock time | Retry after `release_after` |
| 21 | ScheduledGrant | Attest or dispute on a scheduled grant | Don't offer those actions |

### institution-registry

| # | Name | Typical cause |
|---|---|---|
| 1 | AlreadyInitialized | `initialize` called twice |
| 2 | NotInitialized | Wrong contract ID, or not initialised |
| 3 | NotAdmin | Reserved |
| 4 | InstitutionNotFound | Unknown institution address |
| 5 | InstitutionExists | Registering an address that is already registered |
| 6 | InvalidStatus | Transition not allowed from the current status |
| 7 | InvalidMetadata | Empty or long name, or country not 2 bytes |
| 8 | NoPendingAdmin | Accepting or cancelling a handover that does not exist |
| 9 | CooldownActive | Re-registering before `reregister_after` |
| 10 | InvalidCooldown | Cooldown of 0 or over 365 days |

Some failures are traps rather than typed errors. They appear as
`Error(Auth, …)` when a signature is missing, `Error(WasmVm, …)` or
`Error(Context, …)` when a cross-contract call traps (for example
`release_term` for a suspended institution, because `payout_of` fails inside
it), and `Error(Budget, …)` when a call runs out of resources.

## Events, for indexers

Each event's first topic is its name as a symbol (`grant_created`,
`term_released`, …), followed by the fields marked `#[topic]` in
`contracts/*/src/events.rs`. The remaining fields are in the event body as a
map keyed by field name. Fetch them with `getEvents`, filtered by the two
contract IDs, as `internal/rpc/client.go` does. A scheduled grant emits
`grant_created` followed by `grant_scheduled` in the same transaction.
Consumers that don't care about schedules can ignore the second one.
