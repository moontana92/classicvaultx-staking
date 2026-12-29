// Puts the staking contract and worthless practice coins on DEVNET. Safe to run again: it continues where it stopped.
import { readFileSync } from "node:fs";
import { createHash } from "node:crypto";
import {
  Connection, LAMPORTS_PER_SOL as SOL, PublicKey, SystemProgram, SYSVAR_CLOCK_PUBKEY, SYSVAR_RENT_PUBKEY,
  Transaction, TransactionInstruction, sendAndConfirmTransaction,
} from "@solana/web3.js";
import {
  createAssociatedTokenAccountIdempotentInstruction, createInitializeMetadataPointerInstruction, createInitializeMintInstruction,
  createMintToInstruction, ExtensionType, getAssociatedTokenAddressSync, getMintLen, LENGTH_SIZE, TOKEN_2022_PROGRAM_ID as T22, TYPE_SIZE,
} from "@solana/spl-token";
import { createInitializeInstruction, pack } from "@solana/spl-token-metadata";
import { COINS, deployer, key, program } from "./keys.mjs";

const url = process.env.RPC || "https://api.devnet.solana.com";
const connection = new Connection(url, "confirmed");
const MAINNET = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";
if ((await connection.getGenesisHash()) === MAINNET) throw new Error("This is mainnet. This launcher is for devnet only.");

const tester = new PublicKey(process.env.TESTER || "3yn9F2NfuWVyet8kJV6vctB8uDxYk4LPNbjfLuh5b98T");
const me = deployer.publicKey;
const LOADER = new PublicKey("BPFLoaderUpgradeab1e11111111111111111111111");
const elf = readFileSync(new URL("./classicvaultx_staking.so", import.meta.url));
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const send = (ixs, signers = []) => sendAndConfirmTransaction(connection, new Transaction().add(...ixs), [deployer, ...signers]);
const u32 = (n) => { const b = Buffer.alloc(4); b.writeUInt32LE(n); return b; };
const u64 = (n) => { const b = Buffer.alloc(8); b.writeBigUInt64LE(BigInt(n)); return b; };
const meta = (pubkey, isWritable = false, isSigner = false) => ({ pubkey, isWritable, isSigner });

console.log("Launch wallet (devnet):", me.toBase58());
console.log("Your wallet           :", tester.toBase58());

async function ensureSol(needed) {
  if ((await connection.getBalance(me)) >= needed) return;
  console.log(`Asking for free practice SOL (${(needed / SOL).toFixed(2)} needed)...`);
  for (const amount of [5, 2, 1, 1]) {
    try {
      const signature = await connection.requestAirdrop(me, amount * SOL);
      await connection.confirmTransaction({ signature, ...(await connection.getLatestBlockhash()) }, "confirmed");
    } catch { /* the free faucet is often busy */ }
    if ((await connection.getBalance(me)) >= needed) return;
    await sleep(1500);
  }
  const have = (await connection.getBalance(me)) / SOL;
  console.log("\nThe free faucet did not give enough practice SOL (have " + have.toFixed(2) + ", need " + (needed / SOL).toFixed(2) + ").");
  console.log("Open https://faucet.solana.com, choose DEVNET, and request SOL for this address:\n\n   " + me.toBase58() + "\n\nThen start this launcher again. It is free.");
  process.exit(2);
}

async function deploy() {
  const [programData] = PublicKey.findProgramAddressSync([program.publicKey.toBuffer()], LOADER);
  if (await connection.getAccountInfo(program.publicKey)) return console.log("Contract is already on this network:", program.publicKey.toBase58());
  // A new build gets its own buffer, so a stopped upload of an older file is never mixed in.
  const buffer = key("buffer:" + createHash("sha256").update(elf).digest("hex"));
  const HEADER = 37;
  const rent = await connection.getMinimumBalanceForRentExemption(HEADER + elf.length);
  const programRent = await connection.getMinimumBalanceForRentExemption(36);
  let info = await connection.getAccountInfo(buffer.publicKey);
  await ensureSol((info ? 0 : rent) + programRent + 0.05 * SOL);
  if (!info) {
    await send([
      SystemProgram.createAccount({ fromPubkey: me, newAccountPubkey: buffer.publicKey, lamports: rent, space: HEADER + elf.length, programId: LOADER }),
      new TransactionInstruction({ programId: LOADER, keys: [meta(buffer.publicKey, true), meta(me)], data: u32(0) }),
    ], [buffer]);
  }
  const SIZE = 900;
  for (let round = 0; ; round++) {
    info = await connection.getAccountInfo(buffer.publicKey);
    const missing = [];
    for (let at = 0; at < elf.length; at += SIZE) {
      const part = elf.subarray(at, at + SIZE);
      if (!info.data.subarray(HEADER + at, HEADER + at + part.length).equals(part)) missing.push(at);
    }
    if (!missing.length) break;
    if (round > 25) throw new Error("Upload is not finishing. Start the launcher again; it will continue.");
    console.log(`Uploading contract: ${Math.round(100 * (1 - (missing.length * SIZE) / elf.length))}%`);
    const { blockhash } = await connection.getLatestBlockhash();
    for (let i = 0; i < missing.length; i += 8) {
      await Promise.all(missing.slice(i, i + 8).map((at) => {
        const part = elf.subarray(at, at + SIZE);
        const tx = new Transaction({ feePayer: me, recentBlockhash: blockhash }).add(new TransactionInstruction({
          programId: LOADER, keys: [meta(buffer.publicKey, true), meta(me, false, true)], data: Buffer.concat([u32(1), u32(at), u64(part.length), part]),
        }));
        tx.sign(deployer);
        return connection.sendRawTransaction(tx.serialize(), { skipPreflight: true, maxRetries: 3 }).catch(() => {});
      }));
      await sleep(connection.rpcEndpoint.includes("127.0.0.1") ? 20 : 900); // stay under the public limit
    }
    await sleep(4000);
  }
  console.log("Uploading contract: 100%. Starting it...");
  await send([
    SystemProgram.createAccount({ fromPubkey: me, newAccountPubkey: program.publicKey, lamports: programRent, space: 36, programId: LOADER }),
    new TransactionInstruction({
      programId: LOADER,
      keys: [meta(me, true, true), meta(programData, true), meta(program.publicKey, true), meta(buffer.publicKey, true),
        meta(SYSVAR_RENT_PUBKEY), meta(SYSVAR_CLOCK_PUBKEY), meta(SystemProgram.programId), meta(me, false, true)],
      data: Buffer.concat([u32(2), u64(elf.length)]),
    }),
  ], [program]);
  console.log("Contract is on:", program.publicKey.toBase58());
}

async function coins() {
  await ensureSol(0.03 * SOL);
  for (const { label, name, mint } of COINS) {
    if (!(await connection.getAccountInfo(mint.publicKey))) {
      const info = { mint: mint.publicKey, name, symbol: label, uri: "", additionalMetadata: [] };
      const space = getMintLen([ExtensionType.MetadataPointer]);
      const lamports = await connection.getMinimumBalanceForRentExemption(space + TYPE_SIZE + LENGTH_SIZE + pack(info).length);
      await send([
        SystemProgram.createAccount({ fromPubkey: me, newAccountPubkey: mint.publicKey, space, lamports, programId: T22 }),
        createInitializeMetadataPointerInstruction(mint.publicKey, null, mint.publicKey, T22),
        createInitializeMintInstruction(mint.publicKey, 6, me, null, T22),
        createInitializeInstruction({ programId: T22, metadata: mint.publicKey, updateAuthority: me, mint: mint.publicKey, mintAuthority: me, name, symbol: label, uri: "" }),
      ], [mint]);
    }
    const ata = getAssociatedTokenAddressSync(mint.publicKey, tester, true, T22);
    if (!(await connection.getAccountInfo(ata))) {
      await send([
        createAssociatedTokenAccountIdempotentInstruction(me, ata, tester, mint.publicKey, T22),
        createMintToInstruction(mint.publicKey, ata, me, 1_000_000n * 1_000_000n, [], T22),
      ]);
    }
    console.log(`${label}: your wallet has ${(await connection.getTokenAccountBalance(ata)).value.uiAmountString}`);
  }
  const [mine, yours] = await Promise.all([connection.getBalance(me), connection.getBalance(tester)]);
  if (yours < 0.1 * SOL && mine > 0.25 * SOL)
    await send([SystemProgram.transfer({ fromPubkey: me, toPubkey: tester, lamports: Math.min(0.5 * SOL, Math.floor(mine - 0.05 * SOL)) })]);
  console.log(`Practice SOL in your wallet: ${((await connection.getBalance(tester)) / SOL).toFixed(3)}`);
}

await deploy();
await coins();
console.log("\nDONE. The practice staking contract is ready.");
