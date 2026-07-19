# On-chain program IDL

This directory holds the committed Anchor IDL for the Edge-Alpha Tracer
`hedge_program` — the deployed on-chain execution target the relayer submits
`EXECUTE_HEDGE` intents against, and which exposes `close_position` for
devnet rent reclamation. The IDL reflects both instructions and both events
(`HedgeExecuted`, `PositionClosed`).

## Files

| File                   | Purpose                                             |
|------------------------|-----------------------------------------------------|
| `hedge_program.json`   | Anchor 0.1.0-spec IDL for the deployed devnet program. |

The IDL is the single source of truth for the on-chain wire contract. It is
generated from `hedge-program/programs/hedge-program/` by `anchor build` and
committed here so judges and integrators can inspect the program's instruction
surface, account layout, and event shape without rebuilding it.

## Deployed instance

| Field      | Value                                          |
|------------|------------------------------------------------|
| Program id | `FjNg9JtskvYNSMhimG3daDK5LmrqKnJ6x8pzK94s4osh` |
| Cluster    | Solana devnet                                  |
|IDL name    | `hedge_program`                                |
| IDL spec   | `0.1.0`                                        |

Verify the live instance with:

    solana program show FjNg9JtskvYNSMhimG3daDK5LmrqKnJ6x8pzK94s4osh --url devnet

## Instruction surface

The deployed program exposes two instructions; both are documented in this IDL:

| Instruction     | Discriminator (hex)                    | Called by                          | Purpose                                         |
|-----------------|----------------------------------------|------------------------------------|-------------------------------------------------|
| `execute_hedge` | `364769e92a979a6e`                     | relayer (`/intent`)                | Record a hedge on-chain at a content-addressed PDA |
| `close_position`| `7b86510031446262`                     | keeper / drain script              | Close a settled/stale PDA and refund its rent   |

## Wire contract with the relayer (`execute_hedge`)

The relayer (`relayer/src/instruction.rs`) and the program
(`hedge-program/programs/hedge-program/src/state.rs`) agree byte-for-byte on:

1. **Instruction discriminator** — `sha256("global:execute_hedge")[..8]` =
   `364769e92a979a6e` (hex) = `[54, 71, 105, 233, 42, 151, 154, 110]` (decimal,
   as it appears in this IDL).
2. **Args layout** — `ExecuteHedgeArgs`, 10 fields, raw Borsh, no version tag.
   Field order, types, and the trailing `hash: [u8;32]` MUST stay identical on
   both sides.
3. **Account layout** — three accounts: `relayer` (signer + writable),
   `hedge_position` PDA (writable), `system_program` (readonly).

Because the wire format is raw Borsh with no version tag, **any** field change
on either side is a breaking change that must be applied simultaneously to both
the relayer and the program.

## `close_position` — rent reclaim

`close_position` is **not** part of the relayer wire contract. It is a keeper
instruction used to drain stale `HedgePosition` PDAs and return their rent to
the recorded relayer. The reference caller is
`scripts/close-positions/drain.mjs`.

1. **Instruction discriminator** — `sha256("global:close_position")[..8]` =
   `7b86510031446262` (hex) = `[123, 134, 81, 0, 49, 68, 98, 98]` (decimal,
   as it appears in this IDL).
2. **Args layout** — none. The instruction data is the 8-byte discriminator
   only.
3. **Account layout** — two accounts: `relayer` (signer + writable; must match
   `hedge_position.relayer`, enforced by `has_one`), and the `hedge_position`
   PDA (writable; re-derived from the cached `hash` + `bump` fields via
   `seeds = [HEDGE_SEED, hash]`). `close = relayer` refunds the full lamport
   balance to the signer.
4. **Authority rule** — only the relayer whose pubkey is stored on the position
   can close it. A different signer is rejected at `has_one = relayer`
   (regression-tested in `tests/close_position.rs`).

## Regenerating

The IDL is produced by `anchor build` and dropped into
`hedge-program/target/idl/`. To regenerate after a program edit:

    cd hedge-program
    anchor build
    cp target/idl/hedge_program.json ../idl/hedge_program.json

Do not edit the IDL by hand — it is a build artifact.