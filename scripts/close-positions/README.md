# close-positions — devnet rent-reclaim drain script

One-shot Node.js tool that closes every stale `HedgePosition` PDA owned by the
deployed `hedge_program` and returns the locked rent lamports to the relayer
that originally recorded each position.

It calls the program's `close_position` instruction (added in the same branch
as this script — see `hedge-program/programs/hedge-program/src/lib.rs`).

## When to run

Run this against devnet whenever the cumulative rent locked in hedge PDAs is
worth reclaiming, or before a clean demo reset. Each `HedgePosition` PDA locks
~3.35 mSOL (~0.00335 SOL); the 26 positions present at the time of writing held
~0.0872 SOL combined.

## Prerequisites

- Node.js ≥ 20
- The on-chain program must already be deployed with `close_position` present
  (program id `FjNg9JtskvYNSMhimG3daDK5LmrqKnJ6x8pzK94s4osh` on devnet).
- A keypair file whose public key matches the `relayer` field stored on the
  positions you want to close. For this project's devnet deployment that is
  `9Bz7p4RWdX7eaR4hFUeCc7aSZjDHsie8q1u8imwavkBN` (the same keypair the
  relayer/keeper uses, located by default at
  `~/.config/solana/id.json`).

## Install

```sh
cd scripts/close-positions
npm install
```

## Run

```sh
# Defaults: devnet RPC, the canonical program id, ~/.config/solana/id.json
node drain.mjs
```

Overridable via environment variables:

| Variable              | Default                                          | Purpose                                |
|-----------------------|--------------------------------------------------|----------------------------------------|
| `RPC_URL`             | `https://api.devnet.solana.com`                  | Solana RPC endpoint                    |
| `PROGRAM_ID`          | `FjNg9JtskvYNSMhimG3daDK5LmrqKnJ6x8pzK94s4osh`   | Target hedge program                   |
| `SOLANA_KEYPAIR_PATH` | `$HOME/.config/solana/id.json`                   | Relayer signer (must match on-chain)   |

Example:

```sh
SOLANA_KEYPAIR_PATH=/path/to/relayer.json \
RPC_URL=https://api.devnet.solana.com \
node drain.mjs
```

## What it does, step by step

1. Loads the relayer keypair and prints its pubkey + balance.
2. `getProgramAccounts(program_id)` — enumerates every account the program
   owns.
3. Decodes each account's `relayer` field (the `HedgePosition` layout from
   `state.rs`) and partitions the set into:
   - **closeable** — `relayer == signer` (will be drained)
   - **foreign-owned** — recorded relayer is a different pubkey (skipped, with
     a log line)
   - **malformed** — data did not match the expected layout (skipped)
4. Batches the closeables into transactions of `CLOSES_PER_TX` (default `8`)
   and submits them, logging each confirmed signature.
5. Prints a `SUMMARY` block: closed / failed / reclaimed lamports, the
   relayer's wallet balance before→after, the net delta, and every signature.
6. Writes a JSON receipt next to the script as `drain-<timestamp>.json` for
   auditability.

## Wire format (why this needs no Anchor SDK)

`close_position` takes no args, so its instruction data is just the 8-byte
Anchor discriminator:

```
sha256("global:close_position")[..8]
  = 7b86510031446262 (hex)
  = [123, 134, 81, 0, 49, 68, 98, 98] (decimal)
```

Accounts (Anchor-declared order):

| # | account          | signer | writable | role                                       |
|---|------------------|:------:|:--------:|--------------------------------------------|
| 0 | `relayer`        |   ✓    |    ✓     | authority (must match recorded) + rent sink |
| 1 | `hedge_position` |        |    ✓     | PDA being closed (lamports → relayer)      |

Because the instruction is just an 8-byte discriminator + two account metas,
the script builds it as a raw `TransactionInstruction` and depends only on
`@solana/web3.js` — no `@coral-xyz/anchor` and no generated SDK required.

## Authority rule (on-chain)

`close_position` is gated by `has_one = relayer` on the `ClosePosition`
accounts struct: only the relayer whose pubkey is stored on the position can
close it. A different signer's transaction is rejected by the program before
the handler runs, and the PDA's lamports stay put. The drain script's
"foreign-owned" filter is a client-side optimisation that skips those up front
to avoid wasting tx fees on guaranteed failures.

## Idempotency / safety

- Closing a PDA twice fails on the second attempt (the account no longer
  exists) — re-running the script after a successful drain is a no-op that
  reports `nothing to close`.
- The script never sends a close for an account it cannot decode; malformed
  accounts are logged and skipped.
- Rent only ever moves to the recorded relayer, never to the script's signer
  (which must be the same key anyway, or every tx fails).
