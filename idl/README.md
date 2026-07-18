# On-chain program IDL

This directory holds the committed Anchor IDL for the Edge-Alpha Tracer
`hedge_program` — the deployed on-chain execution target the relayer submits
`EXECUTE_HEDGE` intents against.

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

## Wire contract with the relayer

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

## Regenerating

The IDL is produced by `anchor build` and dropped into
`hedge-program/target/idl/`. To regenerate after a program edit:

    cd hedge-program
    anchor build
    cp target/idl/hedge_program.json ../idl/hedge_program.json

Do not edit the IDL by hand — it is a build artifact.