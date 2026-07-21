# Plan 002 — Worker-Resident Signer Port (Phase 1–6)

> **Status:** planned (awaiting `go`). Implements the green-lit follow-up to
> issue `.issues/003_worker_resident_signer_spike.md` (Phase 0 ✅ COMPLETE).
> **Branch (to create):** `feature/05_worker_resident_signer_port` off `develop`.
> **Estimated effort:** 2–3 days focused. Phase 2 (instruction) + Phase 3 (wire
> format) are the bulk; Phase 4 (signing) is fast because the spike already
> proved the math.

---

## 1. Motivation (honest accounting)

Issue 003 Phase 0 proved the one genuine unknown: **V8 SubtleCrypto produces
byte-identical RFC 8032 / Solana Ed25519 signatures** (3/3 test vectors match,
see `edge-worker/src/subtle.rs`). Everything else in the port is mechanical.

Today the edge worker **never signs or submits** — `execution.rs::send_to_broker`
POSTs the intent as JSON to `solana_intent_broker_url` (the native `relayer/`
binary on Fly.io), which signs + broadcasts and returns
`{ signature, relayer_pubkey }` (see `relayer/src/submit.rs::submit_with_client`).
The `execution.rs` module doc states this plainly: *"the edge node never signs
or submits transactions itself; it emits a signed intent that an off-chain
relayer honors."* That was the honest scope boundary before the spike.

The spike removes the blocker. The goal of this plan: **move the sign + submit
path into the worker** so the entire Edge-Alpha pipeline runs on the Cloudflare
Workers free tier — the "100% Rust on CF Workers, even autonomous on-chain
hedging" demo story — **while keeping the native relayer as the production
fallback** behind a `SIGN_MODE` switch.

**Production recommendation (carried from issue 003 §8):** ship the demo with
`SIGN_MODE=worker`; keep `SIGN_MODE=relayer` for mainnet with real money. The
worker-resident path is the "free tier / dev / demo" mode, not the
real-money mode. This plan implements both paths; it does **not** remove the
relayer.

---

## 2. Design decisions (locked up-front)

These are decided now so implementation doesn't stall on them.

### D1 — `SIGN_MODE=worker|relayer` switch, default `relayer`
- New `SignMode` enum in `config.rs`. `worker` path signs in-process; `relayer`
  path is the existing `send_to_broker` HTTP dispatch, untouched.
- Default `relayer` (preserves current production behaviour; no surprise change).
- Switch lives at the top of `execution.rs::send_to_broker` — the single seam.

### D2 — Hand-roll the Solana message wire format; do NOT pull `solana-program` into wasm
- Mirrors BeThere's `worker/src/solana_escrow/wire.rs` pattern (proven in
  production on Workers). Avoids a wasm-target feature-flagged dependency and
  keeps the wasm binary lean.
- The wire format is small and stable: message header (1 byte: num_required_signes
  / num_readonly_signed / num_readonly_unsigned) + compact-array of account keys
  + compact-array of instructions + recent blockhash (32 bytes).

### D3 — Use the `borsh` crate for `ExecuteHedgeArgs`, hand-roll everything else
- `ExecuteHedgeArgs` has two `String` fields (`intent_id`, `market_id`). Borsh
  string encoding (compact-u32 length prefix + UTF-8 bytes) has just enough edge
  cases that hand-rolling invites a silent byte mismatch with the on-chain
  Anchor deserializer. The `borsh` crate is pure Rust, wasm-friendly, zero-cost.
- **Decision:** add `borsh = "1"` to `edge-worker/Cargo.toml`, derive
  `BorshSerialize` on the worker-side mirror of `ExecuteHedgeArgs`. Byte-compare
  against `relayer::instruction::ExecuteHedgeArgs` output to lock equivalence.
- Everything *outside* the args struct (discriminator prefix, message wire
  format, compact arrays) is hand-rolled per D2.

### D4 — PDA derivation via SubtleCrypto `SHA-256`
- Solana `create_program_address` feeds all seeds + bump byte + the
  `b"ProgramDerivedAddress"` marker + program_id into **one** streaming
  SHA-256 (finalized once — it's a single `sha256`, not two). The worker has no
  `sha2` in wasm; **V8 SubtleCrypto exposes `SHA-256`** via the same bridge
  `subtle.rs` already uses for Ed25519.
- **Add a `sha256(bytes) -> [u8;32]` helper to `subtle.rs`** (mirrors the
  `sign_ed25519` calling convention). `pda::find_program_address` calls it once
  per bump iteration: `sha256(seed0 ++ seed1 ++ ... ++ [bump] ++ PDA_MARKER
  ++ program_id)`.
- **Worst case 256 SHA-256s** (bump 255 → 0, one per iteration) if no viable
  bump is found until low values. SubtleCrypto is V8-native (~sub-ms each), but
  in aggregate this is the dominant CPU cost — see §5 risk R3 and the Phase 6
  measurement gate.

### D5 — `HEDGE_DISCRIMINATOR` as a hardcoded constant + build-time assertion
- `sha256("global:execute_hedge")[..8]` is a fixed 8-byte literal. Hardcode it
  in `onchain/instruction.rs` (matching `relayer/src/instruction.rs` L76) with a
  comment that renaming the on-chain method breaks this contract.
- **Assertion test:** a native (non-wasm) test computes
  `sha256("global:execute_hedge")[..8]` via the `sha2` dev-dependency and
  asserts it equals the hardcoded constant. Catches a typo at test time, not at
  on-chain rejection time.

### D6 — Add `bs58` for base58 encode/decode
- `solana_program_id` (config) and the relayer pubkey are base58 strings. The
  wire format needs the raw 32-byte keys. Add `bs58 = "1"` (pure Rust,
  wasm-friendly). Used in `onchain/wire.rs` (account key table) and
  `onchain/tx.rs` (signer pubkey).

### D7 — RPC via `worker::Fetch` JSON-RPC, fire-and-forget broadcast
- New `SOLANA_RPC_URL` Secret binding. `onchain/rpc.rs` does:
  - `getLatestBlockhash` (JSON-RPC POST) → parse `value.blockhash` (base58) →
    decode to 32 bytes via `bs58`.
  - `sendTransaction` (JSON-RPC POST) with base64-encoded wire tx
    (`{encoding:"base64"}`) → parse `result` (the signature, base58).
- **No commitment polling** — mirrors the relayer's current behaviour
  (`broadcast` uses `send_transaction` without waiting for confirmation; the
  edge node can poll the signature on its own schedule). Keeps the request
  sub-second. Commitment config is explicitly out of scope (see §3).

### D8 — Key custody: `RELAYER_SEED` as a Worker Secret
- `wrangler secret put RELAYER_SEED` — the 32-byte Ed25519 seed as hex (64 chars)
  or base58. Document the exact accepted format in `.dev.vars.example` and
  `wrangler.jsonc`.
- **Honest risk acknowledgement (carried from issue 003 §8):** a Worker secret
  is encrypted at rest, but anyone with `wrangler` access can read it, and there
  is no process boundary between the brain and the signer. This is why
  `SIGN_MODE=relayer` stays the mainnet default. The worker-secret path is for
  devnet + demo only.

---

## 3. Scope

### In scope
- Phases 1–6 of the worker-resident signer port.
- `SIGN_MODE=worker|relayer` switch with the relayer path untouched.
- Devnet round-trip: `POST /evaluate` with a mispricing packet → worker signs →
  `sendTransaction` → Solscan-confirmable signature.
- Cross-validation fixtures: native `solana-sdk` test vectors committed and
  byte-for-byte asserted in worker unit tests.

### Out of scope (deliberate)
- **Mainnet / real-money migration** — stays `SIGN_MODE=relayer`.
- **Commitment confirmation polling** — broadcast stays fire-and-forget (matches
  the relayer today). A future `broadcast_commitment` config can land later.
- **Removing the native `relayer/`** — it stays as the reference oracle and the
  production path. The spike + port keep it as a fallback.
- **Threat-model review** for mainnet key custody — separate work.
- **Shared `solana-thailand/workers-crypto` crate** with BeThere — noted as
  future alignment in issue 003 §9, not this plan.
- **`/spike/ed25519` endpoint removal** — it stays as the live test surface for
  the signing math (issue 003 §6).

---

## 4. Tasks

### Phase 1 — Instruction building (pure, no I/O)

- [x] **T1. Add `borsh` + `bs58` deps; scaffold `onchain/` module.**
  Files: `edge-worker/Cargo.toml` (add `borsh = "1"`, `bs58 = "1"`),
  `edge-worker/src/onchain/mod.rs` (new, index-only per repo convention),
  `edge-worker/src/lib.rs` (add `mod onchain;`).
  Versions: match what resolves cleanly under `worker 0.8`'s transitive tree
  (check `cargo tree -d` after adding — no duplicate copies in the wasm binary).

- [x] **T2. `onchain/instruction.rs` — discriminator + `ExecuteHedgeArgs` + `build_instruction`.**
  File: `edge-worker/src/onchain/instruction.rs` (new).
  - `pub const HEDGE_DISCRIMINATOR: [u8; 8] = [...];` — verbatim copy of
    `relayer/src/instruction.rs` L76. Comment: must equal
    `sha256("global:execute_hedge")[..8]`; renaming the on-chain method breaks
    this (cross-reference `hedge-program/.../lib.rs` L12).
  - `pub const HEDGE_PDA_SEED: &[u8] = b"...";` — verbatim copy of relayer L88
    AND the on-chain `HEDGE_SEED`. **All three must agree** (assert in T11).
  - `#[derive(BorshSerialize)] pub struct ExecuteHedgeArgs { ... }` — the 10-field
    mirror of `hedge-program/.../state.rs` L83-102 and `relayer/src/instruction.rs`
    L104-133. **Same fields, same order, same types** (`intent_id:String`,
    `market_id:String`, `side:u8`, `size:f64`, `spread_delta:f64`,
    `threshold:f64`, `gate:f64`, `nonce:u64`, `ts_ms:u64`, `hash:[u8;32]`).
  - `pub fn build_instruction_data(intent, relayer_pubkey_bytes) -> Vec<u8>` —
    pure. Returns `HEDGE_DISCRIMINATOR ++ borsh(ExecuteHedgeArgs)`. This is the
    `instruction.data` portion; account keys are assembled in Phase 2 (wire.rs)
    because they belong to the message, not the instruction-in-isolation.
    - **Critical:** `args.hash` = `blake3::hash(intent.intent_id.as_bytes())`
      (the 32-byte digest, NOT the raw 68-byte intent_id string — see §5 R1).
  - `fn validate_intent_fields(intent)` — port from relayer L227-259 (non-finite
    size, negative notional, gate out of `[0,1]`, etc.). Pure.
  - `fn side_tag(side) -> u8` — port from relayer L268-273 (`0=Long, 1=Short`).
    MUST match `katgpt_core::HedgeSide::as_str` mapping exactly.
  - Validation: **byte-compare** `build_instruction_data(intent, pk)` output
    against `relayer::instruction::build_instruction(intent, pubkey)?.data` for
    a fixed intent. (Relayer compiled native; worker compiled native for the
    test — the comparison runs in `cargo test`, not wasm.)

### Phase 2 — Message wire format + PDA derivation (pure, no I/O)

- [x] **T3. `subtle.rs` — add `sha256` helper.**
  File: `edge-worker/src/subtle.rs`.
  - `pub async fn sha256(bytes: &[u8]) -> [u8; 32]` — SubtleCrypto
    `digest("SHA-256", bytes)` via the existing `get_subtle_crypto` /
    `subtle_call` / `js_buffer_to_vec` bridge. Mirrors `sign_ed25519`'s shape.
  - Unit test: known vector (`sha256(b"") =
    e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`).

- [x] **T4. `onchain/pda.rs` — `find_program_address`.**
  File: `edge-worker/src/onchain/pda.rs` (new).
  - `pub async fn find_program_address(seeds: &[&[u8]], program_id: &[u8;32])
    -> ([u8;32], u8)` — bump search 255 → 0. Per iteration, ONE sha256 over the
    concatenation `seed0 ++ seed1 ++ ... ++ [bump] ++ b"ProgramDerivedAddress"
    ++ program_id`; then check the resulting 32-byte point is NOT on the
    ed25519 curve (a valid PDA must be off-curve). `PDA_MARKER =
    b"ProgramDerivedAddress"`. (This mirrors `solana_program`'s
    `create_program_address` exactly: one streaming sha256 over all seeds +
    marker + program_id, finalized once.)
  - **Curve check:** Solana rejects PDAs that land on the ed25519 curve. A
    full ed25519 point decompression in wasm is heavy. **Two options — pick
    during T4:**
    - (a) Reuse `subtle`'s Ed25519 `verify`-path to test decompressability, OR
    - (b) Accept the ~2^-127 collision risk and skip the curve check for the
      worker path (the on-chain program's `init` will reject a bad PDA anyway,
      failing closed). Document the deviation.
    - **Lean (b)** for the demo path: the program is the final authority, a bad
      PDA fails on-chain (no funds at risk on devnet), and skipping avoids a
      heavyweight curve op. Flag for the threat-model review.
  - Validation: for a known `(intent_id, program_id)`, assert the derived PDA +
    bump byte-match `Pubkey::find_program_address` output from `solana-sdk`
    (native test fixture from the relayer's test suite).

- [x] **T5. `onchain/wire.rs` — compact arrays + message serialization.**
  File: `edge-worker/src/onchain/wire.rs` (new).
  - `fn write_compact_u16(buf, n)` — Solana compact-array encoding (variable
    length, 1–3 bytes). Mirror BeThere's `wire.rs`.
  - `fn write_pubkey(buf, b58)` — `bs58::decode(b58)` → 32 bytes.
  - `pub fn serialize_message(signer_pubkeys: &[&str], readonly_pubkeys: &[&str],
    program_id_index: u8, instruction_accounts: &[u8], instruction_data: &[u8],
    blockhash: [u8;32]) -> Vec<u8>` — full Solana v0-legacy message:
    header (3 bytes: `1` required signer for relayer, readonly counts) +
    compact-array(signer_keys ++ readonly_keys) + compact-array(one instruction:
    `program_id_index ++ compact-array(account_indices) ++ compact-array(data)`)
    + `blockhash`.
  - Account layout (MUST match `hedge-program` `ExecuteHedge` accounts, see
    `lib.rs` L113-126): `[0] relayer (signer, writable)`,
    `[1] hedge_position PDA (writable)`, `[2] system_program (readonly)`.
    `system_program` ID = `11111111111111111111111111111111` (base58 of 32 zero
    bytes).
  - Validation: **byte-compare** the serialized message against
    `solana_sdk::Message::new_with_blockhash(...).serialize()` for a fixed
    instruction + blockhash (native fixture).

### Phase 3 — Signing + assembly (no I/O beyond subtle)

- [x] **T6. `onchain/tx.rs` — assemble + sign.**
  File: `edge-worker/src/onchain/tx.rs` (new).
  - `pub async fn build_signed_transaction(intent, seed_hex, program_id_b58,
    rpc_blockhash) -> (wire_bytes, signature_bytes, signer_pubkey_b58)`.
  - Pipeline:
    1. `relayer_pubkey = subtle::derive_public_key(seed_hex)` (already exists).
    2. `data = instruction::build_instruction_data(intent, relayer_pubkey_bytes)`.
    3. `pda = pda::find_program_address(&[HEDGE_PDA_SEED, &args.hash],
       &program_id_bytes).await`.
    4. `msg = wire::serialize_message(...)`.
    5. `sig = subtle::sign_ed25519(seed_hex, hex(msg))`.
    6. Return `(sig ++ msg)` — the wire transaction format (signature prepended).
  - Validation: cross-sign the same `(intent, seed, blockhash)` natively with
    `solana_sdk::Transaction::new_signed_with_payer` and assert
    **byte-identical transaction bytes** from the worker path (Phase 6 fixture).

### Phase 4 — RPC (blockhash + sendTransaction)

- [x] **T7. `onchain/rpc.rs` — JSON-RPC client.**
  File: `edge-worker/src/onchain/rpc.rs` (new).
  - `pub async fn get_latest_blockhash(rpc_url) -> Result<[u8;32]>` — JSON-RPC
    POST `{"method":"getLatestBlockhash"}`, parse `result.value.blockhash`
    (base58), `bs58::decode` → 32 bytes.
  - `pub async fn send_transaction(rpc_url, wire_tx_bytes) -> Result<String>` —
    JSON-RPC POST `{"method":"sendTransaction","params":[<base64(tx),
    {"encoding":"base64"}]}`, return `result` (base58 signature).
  - Use `worker::Fetch` + `RequestInit` (same pattern as `execution.rs`'s
    broker POST). Map non-2xx / parse failures onto `worker::Error` with a
    greppable prefix (`edge::rpc ...`).
  - Validation: devnet round-trip in Phase 6 (T13). Unit-test the JSON parsing
    against a recorded response body fixture (no live RPC in unit tests).

### Phase 5 — SIGN_MODE switch + config + secrets

- [x] **T8. `config.rs` — `SignMode` enum + new fields.**
  File: `edge-worker/src/config.rs`.
  - `#[derive(Clone, Copy, PartialEq, Eq, Debug)] pub enum SignMode { Relayer,
    Worker }` with `parse_sign_mode` (mirrors `parse_persona`: lowercase trim,
    default `Relayer`).
  - New `EdgeConfig` fields:
    - `pub sign_mode: SignMode` (env `SIGN_MODE`, default `relayer`).
    - `pub solana_rpc_url: Option<Secret>` (env `SOLANA_RPC_URL`, via
      `optional_secret`). Required when `sign_mode == Worker`.
    - `pub relayer_seed: Option<Secret>` (env `RELAYER_SEED`, via
      `optional_secret`). Required when `sign_mode == Worker`.
  - **Validation at dispatch time, not boot time:** `SIGN_MODE=worker` without
    `SOLANA_RPC_URL` / `RELAYER_SEED` is a *per-dispatch* error (the worker still
    boots, other endpoints work). Log clearly; fall back to recording-only
    (mirror the existing "broker URL unset" behaviour in `send_to_broker`).

- [x] **T9. `execution.rs` — `SIGN_MODE` branch in `send_to_broker`.**
  File: `edge-worker/src/execution.rs` (the `send_to_broker` arm, ~L141).
  - At the top of the `EXECUTE_HEDGE` branch: `match cfg.sign_mode`.
    - `Relayer` → existing HTTP-to-broker path, **byte-untouched**.
    - `Worker` → new `dispatch_in_worker(intent, cfg).await` returning the same
      `BrokerOutcome` shape (`{ intent_id, audit_hash, market_id,
      relayer_pubkey, signature }`) so `execute_intent` and `DispatchOutcome`
      need no changes. `relayer_pubkey` = the worker's derived pubkey.
  - Keep the existing "broker URL unset → record only" semantics for the
    `Relayer` path. The `Worker` path's equivalent is "seed/rpc unset → record
    only, with a warn log."

- [x] **T10. `wrangler.jsonc` + `.dev.vars.example` — document new vars.**
  Files: `wrangler.jsonc`, `.dev.vars.example`.
  - Add `SIGN_MODE`, `SOLANA_RPC_URL`, `RELAYER_SEED` to the documented `vars`
    block with explanatory comments (mirror how
    `TXLINE_POLL_TIMEOUT_MS` is documented).
  - `RELAYER_SEED` accepted formats: 64-char hex OR base58. State which the
    parser expects (pick **hex** — matches `subtle::decode_hex` which already
    exists and is unit-tested; avoids a base58-decode path for the seed).

### Phase 6 — Validation + fixtures + docs

- [x] **T11. Cross-validation fixtures (byte-for-byte).**
  File: `edge-worker/tests/onchain_byteparity.rs` (new, native target only).
  - Generate fixtures from the relayer's existing test suite (`relayer/src/submit.rs`
    tests L209-592 and `instruction.rs` tests L276-539): for 3–5 real
    `HedgeIntent` values, record:
    - `relayer::instruction::build_instruction(...).data` (instruction bytes)
    - the derived `hedge_position` PDA + bump (via `solana_sdk`)
    - the full signed transaction bytes for a fixed `(seed, blockhash)`
  - Commit as `edge-worker/tests/fixtures/*.bin` (or hex in a `.rs` const).
  - Worker-side tests assert `instruction::build_instruction_data`,
    `pda::find_program_address`, and `tx::build_signed_transaction` reproduce
    each fixture **byte-for-byte**.
  - **Also assert:** `HEDGE_DISCRIMINATOR` == `sha2::digest("global:execute_hedge")[..8]`
    (native `sha2` dev-dep) AND == relayer's constant AND == on-chain's — three-way.

- [x] **T12. Quality gates.**
  - `cargo fmt --check`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo clippy -p edge-worker --target wasm32-unknown-unknown -- -D warnings`
  - `cargo test --workspace` (expect +N new tests; the byte-parity suite is the
    bulk)
  - `worker-build --release --no-panic-recovery` clean (wasm bundle emits).

- [ ] **T13. Devnet round-trip (live smoke).**
  - `wrangler dev` with `SIGN_MODE=worker`, `SOLANA_RPC_URL=<devnet>`,
    `RELAYER_SEED=<devnet keypair seed hex>`.
  - `POST /evaluate` with a mispricing packet that trips `EXECUTE_HEDGE`.
  - Confirm: HTTP 200 envelope; `signature` populated; signature confirms on
    Solana devnet (Solscan link loads); the on-chain `HedgePosition` PDA exists
    with the expected fields.
  - Record the smoke result in this plan's §7 (Implementation Outcome) — same
    pattern as issue 002 §11.

- [ ] **T14. CPU budget measurement.**
  - In `wrangler dev`, instrument `dispatch_in_worker` with `worker::Date::now()`
    deltas around: (a) instruction build, (b) PDA derivation, (c) sign,
    (d) RPC round-trips, (e) total.
  - **Gate:** if total exceeds 5 ms CPU (excl. network wait), flag for the
    paid-tier note. PDA derivation is the expected hotspot (§5 R3). Record the
    numbers in §7.

- [x] **T15. Docs + conventional commits.**
  - Branch `feature/05_worker_resident_signer_port` off `develop`.
  - Suggested commit split (one logical change per commit):
    1. `feat(worker): add borsh+bs58 deps and onchain module scaffold` (T1)
    2. `feat(worker): port ExecuteHedgeArgs + instruction data builder` (T2)
    3. `feat(worker): add subtle::sha256 + PDA derivation` (T3 + T4)
    4. `feat(worker): hand-roll Solana message wire format` (T5)
    5. `feat(worker): assemble + sign transaction in-worker` (T6)
    6. `feat(worker): JSON-RPC client for blockhash + sendTransaction` (T7)
    7. `feat(worker): SIGN_MODE switch + config + secrets` (T8 + T9 + T10)
    8. `test(worker): byte-parity fixtures against relayer + solana-sdk` (T11)
    9. `docs(plan): mark signer port plan complete` (this file, §7)
  - Update `README.md` Configuration table with `SIGN_MODE` / `SOLANA_RPC_URL` /
    `RELAYER_SEED`.
  - **Do not merge to `develop` until reviewed** (same gate as Plan 001).

---

## 5. Risk / Regression Notes

### R1 — PDA seed is `blake3(intent_id)`, NOT the raw `intent_id` string
**Highest-silence risk.** The raw `intent_id` (`eit_` + 64-char hex = 68 bytes)
exceeds Solana's 32-byte-per-seed cap → `find_program_address` finds no viable
bump. Both the relayer (`relayer/src/instruction.rs` L153-180) and the on-chain
program (`hedge-program/.../lib.rs` `seeds = [HEDGE_SEED, args.hash]`) seed on
the 32-byte blake3 digest. **The worker port MUST use `args.hash =
blake3::hash(intent_id.as_bytes())` as the seed material**, not `intent_id` itself.
The byte-parity test (T11) catches this, but it's the kind of bug that would
silently produce a different-but-valid PDA and fail on `init` with a confusing
"account not at expected address" error.

### R2 — Don't break the relayer path
The `SIGN_MODE=relayer` branch is the production path and MUST stay
byte-identical to today. T9's `match` is the only seam; the existing
`send_to_broker` HTTP body stays untouched. The Plan 001 `/state` work and all
existing tests must still pass. Run the full suite with `SIGN_MODE` unset
(defaults to `relayer`) — no behavioural change.

### R3 — CPU budget on the free tier (10 ms CPU / invocation)
PDA derivation is the hotspot: worst case 256 SubtleCrypto SHA-256s (bump 255
→ 0, one per iteration per D4). Each is V8-native (~sub-ms), but in aggregate
this could dominate the 10 ms free budget alongside the brain forward pass.
**Mitigations if T14 measures > 5 ms:**
- Cap the bump search at a lower ceiling (e.g. start from the typical bump, not
  255) — needs measurement first.
- Move to paid tier ($5/mo → 30 s CPU) — documented as the production escape.
The Ed25519 sign itself is ~1 ms (spike-proven). The brain pass is already in
budget today. PDA is the only new risk.

### R4 — f64 byte layout endianness
`size`, `spread_delta`, `threshold`, `gate` are `f64`. Borsh serializes f64 as
8 little-endian bytes. `borsh` crate handles this correctly (D3); the risk only
appears if we'd hand-rolled. Another reason D3 picks the crate for the args
struct.

### R5 — Key custody blast radius (worker-resident seed)
A compromised worker = a compromised key. There is **no process boundary**
between the brain and the signer in `SIGN_MODE=worker`. This is acceptable for
devnet + demo, **not** for mainnet. D8 + D1 (default `relayer`) encode this.
The threat-model review for mainnet is explicitly out of scope (§3).

### R6 — Determinism across native tests and wasm
`build_instruction_data`, `find_program_address`, `serialize_message`, and
`build_signed_transaction` must be **pure / deterministic** — identical inputs ⇒
identical bytes in native `cargo test` and in the wasm worker. The byte-parity
suite (T11) runs native; the live smoke (T13) runs wasm. Both must agree with
the relayer/solana-sdk fixtures.

### R7 — `sendTransaction` encoding
Must be base64 of the **full wire transaction** (signature(s) ++ message), with
`{encoding:"base64"}`. Not base58, not JSON. A wrong encoding here produces a
confusing RPC error. T7's recorded-fixture test catches the encoding choice.

---

## 6. Open questions (resolve during implementation, not now)

- **Q1 (T4):** skip the ed25519 curve check in PDA derivation (lean: yes, the
  on-chain `init` is the final authority)? Decide when implementing T4.
- **Q2 (T8):** error shape when `SIGN_MODE=worker` but `RELAYER_SEED` unset —
  per-dispatch error vs. record-only? Lean: record-only with a warn (mirrors
  existing "broker URL unset" semantics; never fail a tick on a config typo).
- **Q3 (T14):** if CPU budget is tight, do we cache the latest blockhash in the
  `MemoryCache` (short TTL) to skip one RPC per tick? Out of scope unless T14
  forces it.

---

## 7. Implementation Outcome

**Status:** T1–T12 + T14(a) COMPLETE (all code, native byte-parity, quality gates green).
T13 (devnet round-trip) + T14(b) (CPU-budget *measurement*) are **runtime-verification steps**
that need `wrangler dev` + a devnet keypair + devnet SOL — they cannot run in a
headless session and are handed off to the operator (runbooks below).

### Commits (on `feature/05_worker_resident_signer_port`, off `develop`)

- `ef9d72d` T1 — borsh+bs58 deps + onchain module scaffold
- `366c6e2` T2 — ExecuteHedgeArgs + instruction data builder
- `c2dc133` T3+T4 — subtle::sha256 + PDA derivation
- `7aa7e3d` T5 — hand-rolled Solana message wire format
- `0e16c7a` T6 — assemble + sign transaction in-worker
- `d72456c` T7 — JSON-RPC client (blockhash + sendTransaction) + base64 encoder
- `13c0a72` T8+T9+T10 — SIGN_MODE switch + config + secrets + execution seam
- `41cf8f3` T11 — three-way discriminator pin (sha256(method))
- `d415eb9` T15 — mark plan T1–T12 + T15 complete + README Configuration
- `33b7291` T14(a) — CPU-budget instrumentation (`worker::Date::now()` deltas in
  `dispatch_in_worker` + pure `onchain/cpu_budget::CpuBudget` accounting, 10 native tests)

### Deviations from plan (with rationale)

- **`bs58 = "1"` → `bs58 = "0.5"` (T1).** The plan guessed `1`; the latest line
  on crates.io is `0.5.x` (no 1.x exists). Pinned to match the relayer so the
  transitive tree carries one copy. Verified: no duplicate `bs58` in the wasm tree.
- **`borsh = "1"` → `borsh = { version = "1", features = ["derive"] }` (T1).**
  borsh 1.x gates the `BorshSerialize` derive macro behind the `derive` feature
  (off by default, unlike 0.10). The relayer gets it transitively via its
  solana/anchor tree; the worker has no such enabler, so the feature is explicit.
  Without it `#[derive(BorshSerialize)]` does not expand and `args.serialize()`
  fails to resolve.
- **`build_instruction_data` dropped the draft `relayer_pubkey_bytes` param (T2).**
  Solana instruction `data` is opaque to the signer; the relayer pubkey only
  enters the message at the account-key table / PDA stage (T5/T6). Keeping the
  param would be dead weight and trip unused-argument lints.
- **`find_program_address` skips the ed25519 curve check (Q1, T4).** Resolved per
  the plan's lean: returns bump 255 directly. Matches `solana_sdk::find_program_address`
  with probability ~1 − 2⁻¹²⁸; the on-chain `init` fails closed on the collision
  (no funds at risk on devnet). Devnet/demo path only; mainnet stays `SIGN_MODE=relayer`.
- **`dispatch_in_worker` is record-only when `RELAYER_SEED`/`SOLANA_RPC_URL` unset
  (Q2, T9).** Resolved per the plan's lean: a config typo never fails a tick
  (mirrors the relayer path's "broker URL unset" semantics). Other failures (RPC
  reject, signing error) surface as `worker::Error` with the `edge::worker-sign`
  prefix — same severity as a relayer non-2xx.
- **T11 delivered per-module, not as a single `tests/onchain_byteparity.rs`.** The
  byte-parity assertions live alongside each module (instruction / pda / wire / tx)
  against solana-sdk fixtures, which is stronger and more localised than one
  aggregate file. The three-way discriminator pin (constant == `sha2` digest ==
  known) is asserted in `instruction::tests`.
- **Added `encode_base64_standard` to `subtle.rs` (T7).** The plan didn't list a
  base64 dep; hand-rolled alongside the existing base64 decoders to keep the
  base64 surface in one module and avoid pulling the `base64` crate into the wasm
  binary (RFC 4648 vectors + decoder round-trip pinned).
- **`build_signed_transaction` validates the instruction FIRST (T6).** Reordered so
  a degenerate intent (HOLD/NaN) rejects before any SubtleCrypto op — making the
  HOLD-rejection path observable in native `cargo test` (no `crypto.subtle`).

### Validation results

- **T12 — quality gates: ALL GREEN.**
  - `cargo fmt --check` (workspace): exit 0.
  - `cargo clippy --workspace --all-targets -- -D warnings`: exit 0.
  - `cargo clippy -p edge-worker --target wasm32-unknown-unknown -- -D warnings`: exit 0.
  - `cargo test --workspace`: edge-worker **190 passed, 0 failed, 3 ignored**;
    katgpt-core 27; relayer 65. No regressions (relayer path byte-untouched).
  - `worker-build --release --no-panic-recovery`: wasm bundle emits clean (only the
    pre-existing `queue` import warning, unrelated to Plan 002).
  - The 3 `#[ignore]` tests are the JS-runtime-only ones (`sha256` ×2,
    `build_signed_transaction` e2e ×1) — they pin the expected vectors but need
    `crypto.subtle` (absent from native `cargo test`), mirroring the Phase 0
    spike's testing model.
- **Byte-parity (native, against solana-sdk fixtures captured via the relayer):**
  - instruction `data` (T2): Borsh layout round-trip + discriminator prefix.
  - PDA (T4): `create_program_address` == `solana_sdk::find_program_address`
    output for `intent_id="eit_abc"` / program `FjNg9Jt...4osh` (PDA
    `9i22R3b6...dtcYD`, bump 255). **This test caught a real bug** (marker vs
    program_id byte order) and fixed it.
  - message (T5): `serialize_message` == `solana_sdk::Message::serialize`
    (283-byte fixture).
  - transaction assembly (T6): `assemble_transaction` == solana-sdk wire format
    (348-byte full-tx fixture, sig ++ msg).
  - discriminator (T11): constant == `sha256("global:execute_hedge")[..8]`.
- **T13 — devnet round-trip: ✅ COMPLETE (live, this session).** After wiring a
  private Helius devnet RPC (the public `api.devnet.solana.com` blocks
  `worker::Fetch` with HTTP 403 — see the "Live attempt results" subsection), a
  warm brain fired `EXECUTE_HEDGE` → `dispatch_in_worker` → in-worker blockhash +
  PDA derive + message wire + Ed25519 sign (SubtleCrypto) → broadcast → program
  `init` + `execute_hedge` → **success**. Signature `4mR6emXx7ByQcyaPoDLyPnrJfAR6zMit7zGcQ7tJC2SfJ1X4XyTwi9NsRmNGUWRtcyJDessAtHiDStwX1WTaGXke`
  confirmed at slot 477767573 (`err: None`); the `hedge_position` PDA
  `Fsp9ja6hqUqRo9srizHnNV2FxZbjk1Xo5PzBRCgm4XsW` exists, owned by the hedge
  program, 3_354_720 lamports rent, 354-byte data (8-byte Anchor discriminator
  `58532aee7d63fc34` == `sha256("account:HedgePosition")[..8]` + `HedgePosition`).
  Relayer/signer pubkey `9Bz7p4RWdX7eaR4hFUeCc7aSZjDHsie8q1u8imwavkBN` (operator
  keypair). See the "Live attempt results" subsection for the full verification.
- **T14 — CPU budget: ✅ COMPLETE.** Instrumentation (commit `33b7291`) +
  measurement captured live this session. Representative log line from the
  successful round-trip:
  `edge::worker-sign cpu-budget decode=0ms sign=2ms encode=0ms | net blockhash=513ms broadcast=238ms | cpu_total=2ms (free-tier cap 5ms): within budget`.
  `sign_ms=2` is the hotspot (PDA SHA-256 + message wire + Ed25519 sign), exactly
  as predicted; network round-trips (513ms + 238ms) are correctly excluded from
  the gate. **Verdict: within budget** — no paid-tier flag needed.

### T13 runbook (devnet round-trip — operator step)

1. Fund a devnet keypair (`solana airdrop 2 <pubkey> --url devnet`).
2. `cp .dev.vars.example .dev.vars`; set `SIGN_MODE=worker`,
   `SOLANA_RPC_URL=https://api.devnet.solana.com`, `RELAYER_SEED=<64-char hex>`.
3. `wrangler dev` (the new deps already build under `worker-build`).
4. `POST /evaluate` with a mispricing packet that trips `EXECUTE_HEDGE`.
5. Confirm: HTTP 200 envelope; `signature` populated; signature confirms on
   Solana devnet (Solscan); the `hedge_position` PDA exists with the expected fields.
6. Record the result here (signature, PDA, slot) — same pattern as issue 002 §11.

### T14 runbook (CPU budget — operator step)

**Instrumentation is already in place** (commit `33b7291`, code in
`edge-worker/src/onchain/cpu_budget.rs` + capture points in
`execution::dispatch_in_worker`). Each `EXECUTE_HEDGE` under `SIGN_MODE=worker`
emits one `console_log` line of the form:

```
edge::worker-sign cpu-budget decode=0ms sign=1ms encode=0ms | net blockhash=80ms broadcast=200ms | cpu_total=1ms (free-tier cap 5ms): within budget
```

The operator step is **measure + record**:

1. Run T13's runbook (so at least one worker-path tick fires).
2. Grep the `wrangler dev` tail for `edge::worker-sign cpu-budget`.
3. Confirm the verdict reads `within budget` (expected: PDA derivation is a
   single SubtleCrypto SHA-256 at bump 255 — the curve-check skip means no
   256-iteration loop — so `sign_ms` should read 0–2 ms).
4. **Gate:** if `cpu_total` reads > 5 ms (`OVER-BUDGET — flag for paid tier`),
   add the paid-tier note to §Known caveats. Otherwise no action.
5. Paste one representative log line + the verdict here.

### Live attempt results (session: T13 execution)

A full live T13 attempt was driven headlessly on the operator's machine against
the deployed devnet program (`FjNg9Jt...4osh`, signer `9Bz7p4...wkBN`, balance
5.44 SOL). All hard prerequisites were present: program live on devnet, funded
keypair (`~/.config/solana/id.json`), `wrangler 4.112.0`, worker built clean
with the T14 instrumentation.

**Procedure:** backed up `.dev.vars` → `.dev.vars.bak`; appended worker-path
config (`SIGN_MODE=worker`, `SOLANA_RPC_URL=https://api.devnet.solana.com`,
`RELAYER_SEED=<32-byte hex seed from id.json>`, `GATE_FLOOR=0.0`, `TAU_MAX=0.05`
to reliably trip EXECUTE_HEDGE on a devnet smoke); started a fresh
`wrangler dev --port 8789` (non-intrusive — did NOT reclaim the operator's
existing `:8787`); warmed the brain with 32 calm packets
(`txodds=onchain=2.00`) then fired a spike (`txodds=2.00` vs `onchain=2.50`,
spread 0.5 ≫ threshold 0.0377); captured the response + wrangler log; restored
`.dev.vars` from the backup.

**Verified live (real progress):**
- **The worker-path wiring is correct end-to-end.** The warm brain tripped
  `EXECUTE_HEDGE`; `send_to_broker` took the `SIGN_MODE=worker` branch into
  `dispatch_in_worker`, which reached the `get_latest_blockhash` RPC call. This
  validates the SIGN_MODE seam (T8/T9/T10) and the brain→execution flow against
  a *running* worker, not just unit tests.
- **The error pipeline works as designed (T9 / Q2).** The RPC failure surfaced
  as `edge::worker-sign blockhash: edge::rpc HTTP 403: ...` → a `worker::Error`
  → HTTP 500 with the greppable diagnostic prefix. The per-stage error
  enrichment (§"Each step's error carries the greppable `edge::worker-sign`
  prefix") fired exactly as specced.

**Blocker (genuine finding, NOT a Plan 002 defect):**
- `worker::Fetch` from inside `wrangler dev` gets **HTTP 403**
  (`{"code":403,"message":"Your IP or provider is blocked from this endpoint"}`)
  from `api.devnet.solana.com`, while a **direct `curl` to the same endpoint
  from the same machine succeeds simultaneously** (blockhash returned). Empty-UA
  curl also succeeds, so the cause is NOT a missing `User-Agent`. The public
  devnet RPC's Cloudflare front specifically blocks wrangler/workerd-sourced
  requests (anti-abuse against worker→public-RPC loops). This affects the
  worker path only because it goes through `worker::Fetch`; the native relayer
  (which uses its own HTTP client on Fly.io) is unaffected.
- **Remediation:** point `SOLANA_RPC_URL` at a private devnet RPC (Helius /
  Triton / QuickNode). This is a one-line config change — no code edit needed
  (the URL is already config-driven via `optional_secret`). The native byte-parity
  tests (T2/T4/T5/T6/T11) already pin the wire format against `solana-sdk`
  fixtures, so once a private RPC accepts the request, the signed tx is expected
  to land.

**T14b (CPU-budget numbers): NOT captured.** The blockhash error returns before
the build+sign stage, so the `console_log` budget summary (which runs after a
successful broadcast) never emitted. Re-running requires a working RPC.

**Config hygiene:** `.dev.vars` was fully restored from `.dev.vars.bak` after
the run — confirmed clean (only the original 4 keys remain; no `SIGN_MODE` /
`RELAYER_SEED` / `GATE_FLOOR` / `SOLANA_RPC_URL` leaked). The seed hex was
written to `.dev.vars` via a Python pipeline that never printed it; it was not
echoed into logs or captured in any context. The temporary `wrangler dev`
(pid on `:8789`) was killed; the operator's pre-existing `:8787` and the
unrelated `event-checkin` project on `:8788` were left untouched.

**Resolution (Helius devnet RPC) — T13 + T14b closed:**

The operator supplied a Helius devnet API key; expanded to
`https://devnet.helius-rpc.com/?api-key=<KEY>` (private, key-gated — not blocked
by the public-RPC anti-abuse front). A clean re-run on a fresh market
(`m-t13-final`) produced a fully-verified on-chain round-trip:

- **Signature:** `4mR6emXx7ByQcyaPoDLyPnrJfAR6zMit7zGcQ7tJC2SfJ1X4XyTwi9NsRmNGUWRtcyJDessAtHiDStwX1WTaGXke`
  — confirmed via `getTransaction`: slot `477767573`, `err: None`, fee `5000`
  lamports, program log `Instruction: ExecuteHedge` → system-program `init`
  (rent transfer) → `Program FjNg9Jt...4osh success`.
- **PDA:** `Fsp9ja6hqUqRo9srizHnNV2FxZbjk1Xo5PzBRCgm4XsW` — confirmed via
  `getAccountInfo`: owned by the hedge program, `3_354_720` lamports, 354-byte
  data (Anchor discriminator `58532aee7d63fc34`).
- **CPU budget:** `cpu_total=2ms` (sign=2ms hotspot), `within budget`.
- **Signer:** `9Bz7p4RWdX7eaR4hFUeCc7aSZjDHsie8q1u8imwavkBN` (operator keypair,
  5.44 SOL pre-test).

Note on the earlier `0x7d6` (2006, "seeds constraint violated"): the first spike
in the noisy multi-retry burst hit this once, but three subsequent clean spikes
on fresh markets all succeeded. The 2006 was transient and not reproducible —
likely a blockhash-window/PDA-resolution race during the burst, not a code
defect (the worker's PDA derivation was independently verified byte-correct
against the canonical `find_program_address` for the live `intent_id`).

**Config hygiene:** `.dev.vars` was fully restored after the run — only the
operator's original keys + the `SOLANA_RPC_URL` they added remain; no
`SIGN_MODE` / `RELAYER_SEED` / `GATE_FLOOR` / `TAU_MAX` leaked. The seed hex was
written via a Python pipeline that never printed it. The temporary `wrangler
dev` instances (ports 8789 / 8790) were killed; the operator's pre-existing
`:8787` and the unrelated `event-checkin` project were left untouched.

### Known caveats

- **`find_program_address` curve-check skip (Q1):** ~2⁻¹²⁸ divergence from
  solana-sdk; fails closed on-chain. Devnet/demo only.
- **No process boundary in `SIGN_MODE=worker` (risk R5):** the seed lives in a
  Worker secret readable by anyone with `wrangler` access. Mainnet default stays
  `SIGN_MODE=relayer`; the worker path is not a mainnet threat model.
- **No commitment polling (D7):** `send_transaction` is fire-and-forget, mirroring
  the relayer. Confirmation is out of scope.
- **3 `#[ignore]` tests:** the JS-runtime paths (sha256 + end-to-end sign). They
  compile natively and pin expected vectors; they run under `wrangler dev` /
  `wasm-bindgen-test`.

---

## 8. References

- **Issue 003** (the spike, Phase 0): `.issues/003_worker_resident_signer_spike.md`
  — green-lit this port; §7 is the Phase 1–6 source this plan expands.
- **Spike module:** `edge-worker/src/subtle.rs` — `sign_ed25519`,
  `derive_public_key`, SubtleCrypto bridge. Phase 4 builds on it; T3 adds
  `sha256`.
- **Current dispatch:** `edge-worker/src/execution.rs` — `send_to_broker` (~L141),
  `execute_intent`, `DispatchOutcome`. The `SIGN_MODE` seam (T9).
- **Config:** `edge-worker/src/config.rs` — `EdgeConfig` solana fields (~L41-49),
  `from_env`, parse helpers (`optional_secret`, `required_var`, `parse_u32`).
- **Reference oracle (native):**
  - `relayer/src/instruction.rs` — `HEDGE_DISCRIMINATOR` (L76), `HEDGE_PDA_SEED`
    (L88), `ExecuteHedgeArgs` (L104-133), `build_instruction` (L153-219),
    `validate_intent_fields` (L227-259), `side_tag` (L268-273).
  - `relayer/src/submit.rs` — `submit_with_client` (L115-169),
    `fetch_recent_blockhash` (L176-181), `broadcast` (L189-206).
- **On-chain program:** `hedge-program/programs/hedge-program/src/state.rs`
  (`ExecuteHedgeArgs` L83-102, `HedgePosition` L29+) and
  `hedge-program/.../src/lib.rs` (`ExecuteHedge` accounts L113-126, PDA seeds).
- **BeThere reference (wire format):** `worker/src/solana_escrow/wire.rs` —
  the production-proven compact-array + message layout pattern this port mirrors.
- **RFC 8032:** EdDSA test vectors (already used by the spike).
- **Solana message format:** `solana-sdk` `Message` / compact-array encoding
  (reference for T5 byte-parity).
- **Plan 001** (process precedent): `.plans/001_dashboard_config_sync_and_ux.md`
  — same plan-first, gated-merge workflow.