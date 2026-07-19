// TxLINE free-tier activation (Phase A, steps 1-4).
//
// Replicates the official `examples/devnet/common/users.ts` `setupUser` flow
// EXACTLY (verified against IDL `txoracle.json` v1.5.6), but stops after
// obtaining the API token — it does NOT proceed to stream odds for an hour
// like the upstream demo script.
//
// Steps:
//   1. Acquire Guest JWT (POST /auth/guest/start, unauthenticated)
//   2. Create the user's Token-2022 ATA for the TxL mint (if missing)
//   3. Submit `subscribe(serviceLevelId=1, weeks=4)` on devnet, confirm
//   4. Wallet-sign `${txSig}::${jwt}` (free tier, leagues=[]) and POST
//      /api/token/activate -> API token
//
// Output: writes jwt.txt + api_token.txt next to this script and prints a
// SUMMARY block. These feed step 5 (`wrangler secret put`).
//
// Run: node activate.mjs   (after `npm install`)
//
// NOTE: subscribe is built as a RAW instruction (no @coral-xyz/anchor). The
// discriminator, arg encoding, account order, and signer/writable flags are
// taken verbatim from the authoritative IDL, so manual construction is
// fully specified and avoids the heavy anchor dependency tree.

import fs from "node:fs";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import {
  Connection,
  Keypair,
  PublicKey,
  SystemProgram,
  Transaction,
} from "@solana/web3.js";
import {
  ASSOCIATED_TOKEN_PROGRAM_ID,
  TOKEN_2022_PROGRAM_ID,
  createAssociatedTokenAccountInstruction,
  getAccount,
  getAssociatedTokenAddressSync,
} from "@solana/spl-token";
import nacl from "tweetnacl";

// ---------------------------------------------------------------------------
// Config (devnet, free tier)
// ---------------------------------------------------------------------------

const RPC_URL = "https://api.devnet.solana.com";
const PROGRAM_ID = new PublicKey("6pW64gN1s2uqjHkn1unFeEjAwJkPGHoppGvS715wyP2J");
const TOKEN_MINT = new PublicKey("4Zao8ocPhmMgq7PdsYWyxvqySMGx7xb9cMftPMkEokRG");

const JWT_URL = "https://txline-dev.txodds.com/auth/guest/start";
const API_BASE = "https://txline-dev.txodds.com/api";

const SERVICE_LEVEL_ID = 1; // free tier
const WEEKS = 4;            // must be a multiple of 4
const SELECTED_LEAGUES = []; // free tier -> empty

// subscribe instruction discriminator (IDL): [254,28,191,138,156,179,183,53]
const SUBSCRIBE_DISCRIMINATOR = Buffer.from([254, 28, 191, 138, 156, 179, 183, 53]);

const KEYPAIR_PATH = process.env.SOLANA_KEYPAIR_PATH
  ?? `${process.env.HOME}/.config/solana/id.json`;

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const log = (...a) => console.log(...a);

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

async function main() {
  // --- Load wallet ---------------------------------------------------------
  const secretKey = Uint8Array.from(JSON.parse(fs.readFileSync(KEYPAIR_PATH, "utf8")));
  const user = Keypair.fromSecretKey(secretKey);
  const userPubkey = user.publicKey;
  log(`[wallet] ${userPubkey.toBase58()}`);
  log(`[keypair] ${KEYPAIR_PATH}`);

  const connection = new Connection(RPC_URL, "confirmed");
  const balanceLamports = await connection.getBalance(userPubkey);
  log(`[balance] ${(balanceLamports / 1e9).toFixed(6)} SOL`);

  // --- Step 1: Guest JWT ---------------------------------------------------
  log("\n[step 1] acquiring Guest JWT...");
  const jwt = await acquireGuestJwt();
  log(`[jwt] len=${jwt.length} head=${jwt.slice(0, 16)}...`);
  logJwtExpiry(jwt);

  // --- Derive addresses ----------------------------------------------------
  const [pricingMatrixPda] = PublicKey.findProgramAddressSync(
    [Buffer.from("pricing_matrix")],
    PROGRAM_ID,
  );
  const [tokenTreasuryPda] = PublicKey.findProgramAddressSync(
    [Buffer.from("token_treasury_v2")],
    PROGRAM_ID,
  );
  const userTokenAccount = getAssociatedTokenAddressSync(
    TOKEN_MINT,
    userPubkey,
    false,
    TOKEN_2022_PROGRAM_ID,
  );
  const tokenTreasuryVault = getAssociatedTokenAddressSync(
    TOKEN_MINT,
    tokenTreasuryPda,
    true, // allowOwnerOffCurve — owner is a PDA
    TOKEN_2022_PROGRAM_ID,
  );

  log("\n[addresses]");
  log(`  program           : ${PROGRAM_ID.toBase58()}`);
  log(`  token mint        : ${TOKEN_MINT.toBase58()} (Token-2022)`);
  log(`  pricing matrix    : ${pricingMatrixPda.toBase58()}`);
  log(`  treasury pda      : ${tokenTreasuryPda.toBase58()}`);
  log(`  treasury vault    : ${tokenTreasuryVault.toBase58()}`);
  log(`  user token acct   : ${userTokenAccount.toBase58()}`);

  // --- Step 2: ensure user Token-2022 ATA exists ---------------------------
  log("\n[step 2] ensuring user Token-2022 ATA exists...");
  const ataInfo = await connection.getAccountInfo(userTokenAccount);
  if (!ataInfo) {
    log("  ATA missing -> creating...");
    await createToken2022Ata(connection, user, userTokenAccount);
    log("  created. waiting 3s for RPC sync...");
    await sleep(3000);
  } else {
    log("  ATA already exists.");
  }

  // Report current TxL balance (diagnostic: subscribe may require tokens).
  let userTokenBalance = null;
  try {
    const acct = await getAccount(connection, userTokenAccount, "confirmed", TOKEN_2022_PROGRAM_ID);
    userTokenBalance = acct.amount;
    log(`  user TxL balance  : ${userTokenBalance.toString()} (raw, 6 decimals)`);
  } catch (e) {
    log(`  user TxL balance  : <unavailable: ${e.message}>`);
  }

  // --- Step 3: subscribe on-chain -----------------------------------------
  log(`\n[step 3] subscribe(serviceLevelId=${SERVICE_LEVEL_ID}, weeks=${WEEKS})...`);
  const subscribeIx = buildSubscribeIx({
    user: userPubkey,
    pricingMatrixPda,
    tokenMint: TOKEN_MINT,
    userTokenAccount,
    tokenTreasuryVault,
    tokenTreasuryPda,
  });
  const txSig = await sendAndConfirm(connection, user, [subscribeIx], "subscribe");
  log(`[subscribe] confirmed: ${txSig}`);
  log(`[subscribe] explorer : https://solscan.io/tx/${txSig}?cluster=devnet`);

  // --- Step 4: activate ----------------------------------------------------
  log("\n[step 4] activating API token...");
  const messageString = `${txSig}:${SELECTED_LEAGUES.join(",")}:${jwt}`;
  log(`[activate] message  : ${messageString.slice(0, 80)}...`);
  const message = new TextEncoder().encode(messageString);
  const sigBytes = nacl.sign.detached(message, user.secretKey);
  const walletSignature = Buffer.from(sigBytes).toString("base64");

  const apiToken = await activateToken(txSig, walletSignature, SELECTED_LEAGUES, jwt);
  log(`[activate] api token: ${apiToken}`);

  // --- Persist -------------------------------------------------------------
  fs.writeFileSync(path.join(SCRIPT_DIR, "jwt.txt"), jwt, "utf8");
  fs.writeFileSync(path.join(SCRIPT_DIR, "api_token.txt"), apiToken, "utf8");
  fs.writeFileSync(
    path.join(SCRIPT_DIR, "tx_sig.txt"),
    txSig,
    "utf8",
  );

  log("\n=== SUMMARY ===========================================================");
  log(`wallet        : ${userPubkey.toBase58()}`);
  log(`tx signature  : ${txSig}`);
  log(`  explorer    : https://solscan.io/tx/${txSig}?cluster=devnet`);
  log(`guest jwt     : ${jwt.slice(0, 24)}... (${jwt.length} bytes)`);
  log(`api token     : ${apiToken}`);
  log(`saved to      : ${SCRIPT_DIR}/{jwt,api_token,tx_sig}.txt`);
  log("=======================================================================");
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

async function acquireGuestJwt() {
  const resp = await fetch(JWT_URL, {
    method: "POST",
    body: "",
    headers: { "Content-Type": "application/json" },
  });
  if (!resp.ok) {
    throw new Error(`/auth/guest/start HTTP ${resp.status}: ${await resp.text()}`);
  }
  const body = await resp.json();
  const tok = (body && typeof body.token === "string") ? body.token.trim() : "";
  if (!tok) throw new Error(`/auth/guest/start returned no token field: ${JSON.stringify(body).slice(0, 200)}`);
  return tok;
}

function logJwtExpiry(jwt) {
  try {
    const payloadB64 = jwt.split(".")[1];
    const json = JSON.parse(
      Buffer.from(payloadB64 + "===", "base64").toString("utf8"),
    );
    if (json.exp) {
      const days = ((json.exp - Math.floor(Date.now() / 1000)) / 86400).toFixed(1);
      log(`[jwt] exp=${json.exp} (${new Date(json.exp * 1000).toISOString()}), ~${days} days`);
    }
  } catch {
    log("[jwt] (could not decode exp)");
  }
}

async function createToken2022Ata(connection, payer, ataAddress) {
  const ix = createAssociatedTokenAccountInstruction(
    payer.publicKey,     // payer
    ataAddress,          // associated token account
    payer.publicKey,     // owner
    TOKEN_MINT,          // mint
    TOKEN_2022_PROGRAM_ID,
    ASSOCIATED_TOKEN_PROGRAM_ID,
  );
  await sendAndConfirm(connection, payer, [ix], "create-ata");
}

// Build the raw `subscribe` instruction. Account order + flags mirror the IDL
// exactly (anchor's .accounts({...}) builder would reorder to this same order).
function buildSubscribeIx({
  user,
  pricingMatrixPda,
  tokenMint,
  userTokenAccount,
  tokenTreasuryVault,
  tokenTreasuryPda,
}) {
  const args = Buffer.alloc(3);
  args.writeUInt16LE(SERVICE_LEVEL_ID, 0);
  args.writeUInt8(WEEKS, 2);
  const data = Buffer.concat([SUBSCRIBE_DISCRIMINATOR, args]);

  const keys = [
    { pubkey: user,               isSigner: true,  isWritable: true  }, // user (1)
    { pubkey: pricingMatrixPda,   isSigner: false, isWritable: false }, // pricing_matrix (2)
    { pubkey: tokenMint,          isSigner: false, isWritable: false }, // token_mint (3)
    { pubkey: userTokenAccount,   isSigner: false, isWritable: true  }, // user_token_account (4)
    { pubkey: tokenTreasuryVault, isSigner: false, isWritable: true  }, // token_treasury_vault (5)
    { pubkey: tokenTreasuryPda,   isSigner: false, isWritable: false }, // token_treasury_pda (6)
    { pubkey: TOKEN_2022_PROGRAM_ID,    isSigner: false, isWritable: false }, // token_program (7)
    { pubkey: SystemProgram.programId,  isSigner: false, isWritable: false }, // system_program (8)
    { pubkey: ASSOCIATED_TOKEN_PROGRAM_ID, isSigner: false, isWritable: false }, // associated_token_program (9)
  ];

  return {
    programId: PROGRAM_ID,
    keys,
    data,
  };
}

async function sendAndConfirm(connection, payer, instructions, label) {
  const latest = await connection.getLatestBlockhash("confirmed");
  const tx = new Transaction({
    recentBlockhash: latest.blockhash,
    feePayer: payer.publicKey,
  });
  for (const ix of instructions) tx.add(ix);
  tx.sign(payer);

  let txSig;
  try {
    txSig = await connection.sendRawTransaction(tx.serialize(), {
      skipPreflight: false,
      maxRetries: 3,
    });
  } catch (e) {
    throw new Error(`[${label}] sendRawTransaction failed: ${e.message}`);
  }

  const confirmation = await connection.confirmTransaction(
    {
      signature: txSig,
      blockhash: latest.blockhash,
      lastValidBlockHeight: latest.lastValidBlockHeight,
    },
    "confirmed",
  );

  if (confirmation.value.err) {
    // Fetch the transaction to surface the on-chain error.
    let detail = JSON.stringify(confirmation.value.err);
    try {
      const txInfo = await connection.getTransaction(txSig, {
        commitment: "confirmed",
        maxSupportedTransactionVersion: 0,
      });
      if (txInfo?.meta?.logMessages) {
        detail += "\n--- program logs ---\n" + txInfo.meta.logMessages.join("\n");
      }
    } catch {
      /* ignore */
    }
    throw new Error(`[${label}] tx ${txSig} FAILED: ${detail}`);
  }
  return txSig;
}

async function activateToken(txSig, walletSignature, leagues, jwt) {
  const resp = await fetch(`${API_BASE}/token/activate`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${jwt}`,
    },
    body: JSON.stringify({ txSig, walletSignature, leagues }),
  });
  const text = await resp.text();
  if (!resp.ok) {
    throw new Error(`/api/token/activate HTTP ${resp.status}: ${text.slice(0, 500)}`);
  }
  let body;
  try {
    body = JSON.parse(text);
  } catch {
    // Plain-string response.
    const tok = text.trim();
    if (!tok) throw new Error(`/api/token/activate returned empty body`);
    return tok;
  }
  const tok = (body && typeof body.token === "string")
    ? body.token
    : (typeof body === "string" ? body : null);
  if (!tok) {
    throw new Error(`/api/token/activate returned unexpected body: ${JSON.stringify(body).slice(0, 300)}`);
  }
  return tok;
}

// ---------------------------------------------------------------------------
main().then(
  () => process.exit(0),
  (err) => {
    console.error("\n[FATAL]", err?.message ?? err);
    if (err?.stack) console.error(err.stack);
    process.exit(1);
  },
);
