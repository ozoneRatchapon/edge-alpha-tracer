// Edge-Alpha Tracer — devnet HedgePosition rent-reclaim tool.
//
// One-shot script: enumerates every HedgePosition PDA owned by the deployed
// hedge program, then closes each one via the `close_position` instruction
// (added in this branch). The program's `close = relayer` constraint returns
// each account's full lamport balance to the recorded relayer signer.
//
// Authority rule on-chain: `has_one = relayer` enforces that only the relayer
// pubkey stored on the position can close it. So this script MUST be run with
// the keypair matching that recorded relayer. By default it reads the standard
// Solana CLI keypair location (`~/.config/solana/id.json`), which for this
// project's devnet deployment is `9Bz7p4RWdX7eaR4hFUeCc7aSZjDHsie8q1u8imwavkBN`.
//
// Wire format: `close_position` takes no args, so its instruction data is just
// the 8-byte Anchor discriminator = sha256("global:close_position")[..8]
//   = [123, 134, 81, 0, 49, 68, 98, 98]
// Accounts (in Anchor-declared order):
//   [0] relayer         — signer + writable (rent sink + fee payer)
//   [1] hedge_position  — writable (PDA being closed)
//
// Run:  SOLANA_KEYPAIR_PATH=~/path/to/id.json node drain.mjs
//         (or set RPC_URL, defaults to public devnet)
//
// Outputs a SUMMARY block with counts, reclaimed lamports, and tx signatures.

import fs from "node:fs";
import path from "node:path";
import process from "node:process";
import {
  Connection,
  Keypair,
  PublicKey,
  SystemProgram,
  Transaction,
  sendAndConfirmTransaction,
} from "@solana/web3.js";

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

const RPC_URL = process.env.RPC_URL ?? "https://api.devnet.solana.com";
const PROGRAM_ID = new PublicKey(
  process.env.PROGRAM_ID ?? "FjNg9JtskvYNSMhimG3daDK5LmrqKnJ6x8pzK94s4osh",
);
const KEYPAIR_PATH =
  process.env.SOLANA_KEYPAIR_PATH ??
  `${process.env.HOME}/.config/solana/id.json`;

// close_position discriminator = sha256("global:close_position")[..8]
const CLOSE_POSITION_DISCRIMINATOR = Buffer.from([
  123, 134, 81, 0, 49, 68, 98, 98,
]);

// Solana transactions are limited to ~1232 bytes; with one close ix per PDA
// (just 2 account metas + 8-byte discriminator), we can fit many per tx, but
// we cap it conservatively to keep signature verification cost predictable.
const CLOSES_PER_TX = 8;

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const log = (...a) => console.log(...a);

// ---------------------------------------------------------------------------
// On-chain HedgePosition layout (must mirror state.rs)
// ---------------------------------------------------------------------------
// After the 8-byte Anchor discriminator:
//   intent_id:   4 (len) + N bytes
//   market_id:   4 (len) + M bytes
//   side:        1
//   size:        8
//   spread_delta:8
//   threshold:   8
//   gate:        8
//   nonce:       8
//   ts_ms:       8
//   hash:        32
//   relayer:     32
//   bump:        1
//
// We only need `relayer` (and optionally `hash`) here. Decode defensively: if
// the account data is malformed, treat it as "skip" rather than crash.
function decodeRelayer(data) {
  // data includes the 8-byte discriminator prefix returned by getProgramAccounts
  try {
    let off = 8;
    const intentLen = data.readUInt32LE(off);
    off += 4 + intentLen;
    const marketLen = data.readUInt32LE(off);
    off += 4 + marketLen;
    off += 1 + 8 + 8 + 8 + 8 + 8 + 8; // side,size,spread,thresh,gate,nonce,ts
    off += 32; // hash
    const relayer = new PublicKey(data.slice(off, off + 32));
    return relayer;
  } catch (err) {
    return null;
  }
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

async function main() {
  // --- Load signer ----------------------------------------------------------
  if (!fs.existsSync(KEYPAIR_PATH)) {
    throw new Error(`keypair not found at ${KEYPAIR_PATH}`);
  }
  const secretKey = Uint8Array.from(
    JSON.parse(fs.readFileSync(KEYPAIR_PATH, "utf8")),
  );
  const relayer = Keypair.fromSecretKey(secretKey);
  log(`[relayer] ${relayer.publicKey.toBase58()}`);
  log(`[keypair] ${KEYPAIR_PATH}`);

  const connection = new Connection(RPC_URL, "confirmed");
  const startBalance = await connection.getBalance(relayer.publicKey);
  log(`[rpc]      ${RPC_URL}`);
  log(`[program]  ${PROGRAM_ID.toBase58()}`);
  log(`[balance]  ${(startBalance / 1e9).toFixed(9)} SOL`);

  // --- Enumerate all HedgePosition PDAs ------------------------------------
  log("\n[scan] enumerating program accounts...");
  const accounts = await connection.getProgramAccounts(PROGRAM_ID, {
    encoding: "base64",
    commitment: "confirmed",
  });
  log(`[scan] found ${accounts.length} account(s) owned by program`);

  // --- Partition into closeable / foreign / malformed -----------------------
  const closeable = [];
  let foreignLamports = 0;
  let malformedCount = 0;

  for (const acc of accounts) {
    // web3.js v1 already returns `account.data` as a decoded Buffer (including
    // the 8-byte Anchor discriminator); do NOT re-wrap in Buffer.from(...).
    const data = acc.account.data;
    const lamports = acc.account.lamports;
    const relayerOnChain = decodeRelayer(data);
    if (relayerOnChain === null) {
      malformedCount += 1;
      log(`  [skip] ${acc.pubkey.toBase58()} — malformed data`);
      continue;
    }
    if (!relayerOnChain.equals(relayer.publicKey)) {
      foreignLamports += lamports;
      log(
        `  [skip] ${acc.pubkey.toBase58()} — relayer ${relayerOnChain.toBase58()} != signer`,
      );
      continue;
    }
    closeable.push({ pubkey: acc.pubkey, lamports });
  }

  const totalReclaimable = closeable.reduce((s, c) => s + c.lamports, 0);

  log("\n[plan]");
  log(`  closeable (signed relayer): ${closeable.length}`);
  log(
    `  foreign-owned (skipped):    ${accounts.length - closeable.length - malformedCount}`,
  );
  log(`  malformed (skipped):        ${malformedCount}`);
  log(
    `  reclaimable lamports:       ${totalReclaimable} (~${(totalReclaimable / 1e9).toFixed(6)} SOL)`,
  );

  if (closeable.length === 0) {
    log("\n[done] nothing to close — exiting.");
    return;
  }

  // --- Close in batches -----------------------------------------------------
  log(
    `\n[drain] closing ${closeable.length} position(s) in batches of ${CLOSES_PER_TX}...`,
  );
  const sigs = [];
  let reclaimed = 0;
  let closed = 0;
  let failed = 0;

  for (let i = 0; i < closeable.length; i += CLOSES_PER_TX) {
    const batch = closeable.slice(i, i + CLOSES_PER_TX);
    const ixs = batch.map((c) => buildCloseIx(c.pubkey, relayer.publicKey));

    const tx = new Transaction().add(...ixs);
    const sig = await sendAndConfirmTransaction(connection, tx, [relayer], {
      commitment: "confirmed",
      skipPreflight: false,
    }).catch((err) => {
      log(`  [batch ${i / CLOSES_PER_TX + 1}] FAILED: ${err.message ?? err}`);
      return null;
    });

    if (sig === null) {
      failed += batch.length;
      continue;
    }

    sigs.push(sig);
    closed += batch.length;
    reclaimed += batch.reduce((s, c) => s + c.lamports, 0);
    log(
      `  [batch ${sigs.length}] ${sig} — closed ${batch.length} (${batch.map((b) => b.pubkey.toBase58().slice(0, 8)).join(", ")})`,
    );

    // Tiny delay to avoid devnet rate-limit hiccups between batches.
    if (i + CLOSES_PER_TX < closeable.length) {
      await sleep(400);
    }
  }

  // --- Summary --------------------------------------------------------------
  const endBalance = await connection.getBalance(relayer.publicKey);
  const netGain = endBalance - startBalance;
  log("\n==================================================================");
  log("SUMMARY — close-positions drain");
  log("==================================================================");
  log(`  closed:             ${closed}/${closeable.length}`);
  log(`  failed:             ${failed}`);
  log(
    `  reclaimed (gross):  ${reclaimed} lamports (~${(reclaimed / 1e9).toFixed(6)} SOL)`,
  );
  log(
    `  relayer balance:    ${(startBalance / 1e9).toFixed(9)} -> ${(endBalance / 1e9).toFixed(9)} SOL`,
  );
  log(
    `  net wallet delta:   ${netGain} lamports (~${(netGain / 1e9).toFixed(6)} SOL)`,
  );
  log(`  (net < gross because tx fees come out of the relayer wallet)`);
  log(`  signatures:`);
  for (const s of sigs) log(`    ${s}`);
  log("==================================================================");

  // Persist a small JSON receipt next to the script for auditability.
  const receipt = {
    ts: new Date().toISOString(),
    rpc: RPC_URL,
    program_id: PROGRAM_ID.toBase58(),
    relayer: relayer.publicKey.toBase58(),
    closed,
    failed,
    reclaimed_lamports: reclaimed,
    signatures: sigs,
  };
  const receiptPath = path.join(
    path.dirname(new URL(import.meta.url).pathname),
    `drain-${Date.now()}.json`,
  );
  fs.writeFileSync(receiptPath, JSON.stringify(receipt, null, 2) + "\n");
  log(`[receipt] ${receiptPath}`);
}

function buildCloseIx(hedgePositionPubkey, relayerPubkey) {
  const keys = [
    { pubkey: relayerPubkey, isSigner: true, isWritable: true },
    { pubkey: hedgePositionPubkey, isSigner: false, isWritable: true },
  ];
  return {
    keys,
    programId: PROGRAM_ID,
    data: CLOSE_POSITION_DISCRIMINATOR,
  };
}

main().catch((err) => {
  console.error("[fatal]", err);
  process.exit(1);
});
