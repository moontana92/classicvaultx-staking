// Puts the compiled contract on Solana from the browser. The wallet approves the payments and becomes the only upgrade key.
import { ComputeBudgetProgram, Connection, Keypair, PublicKey, SystemProgram, SYSVAR_CLOCK_PUBKEY, SYSVAR_RENT_PUBKEY, Transaction, TransactionInstruction } from "@solana/web3.js";
import { confirm, send, type Wallet } from "./staking";

const LOADER = new PublicKey("BPFLoaderUpgradeab1e11111111111111111111111");
const BUFFER_HEADER = 37, DATA_HEADER = 45, PROGRAM_SIZE = 36, PART = 900;
/** Pays only the small fees of the upload. The big deposit never touches this key. */
const UPLOAD_FEES = 6_000_000;

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
const u32 = (n: number) => { const b = Buffer.alloc(4); b.writeUInt32LE(n); return b; };
const u64 = (n: number) => Buffer.concat([u32(n), u32(0)]);
const meta = (pubkey: PublicKey, isWritable = false, isSigner = false) => ({ pubkey, isWritable, isSigner });
const loader = (keys: ReturnType<typeof meta>[], data: Buffer) => new TransactionInstruction({ programId: LOADER, keys, data });

export type Helpers = { helper: Keypair; buffer: Keypair };
export const HELPER_MESSAGE = "CLASSICVAULTX contract upload\n\nThis free signature creates a temporary upload key on this computer. It moves no money.";

/** The temporary keys come from the wallet's own signature, so they can always be made again, even after a crash. */
export async function helpersFrom(signature: Uint8Array, elf: Uint8Array): Promise<Helpers> {
  const hash = async (label: string, extra: Uint8Array) =>
    new Uint8Array(await crypto.subtle.digest("SHA-256", Buffer.concat([Buffer.from(label), signature, extra])));
  return { helper: Keypair.fromSeed(await hash("helper", new Uint8Array())), buffer: Keypair.fromSeed(await hash("buffer", elf)) };
}

export async function launchCost(connection: Connection, elf: Uint8Array) {
  const [data, program] = await Promise.all([
    connection.getMinimumBalanceForRentExemption(DATA_HEADER + elf.length), connection.getMinimumBalanceForRentExemption(PROGRAM_SIZE),
  ]);
  return { deposit: data + program, fees: UPLOAD_FEES + 200_000 };
}

export const isLaunched = async (connection: Connection, program: PublicKey) => (await connection.getAccountInfo(program))?.executable === true;

/** Step 1 (wallet approves): reserves the space. */
export async function startUpload(connection: Connection, wallet: Wallet, { helper, buffer }: Helpers, elf: Uint8Array) {
  const me = wallet.publicKey;
  const [info, fees] = await Promise.all([connection.getAccountInfo(buffer.publicKey), connection.getBalance(helper.publicKey)]);
  const ixs: TransactionInstruction[] = [];
  if (!info) {
    // Same size as the final program data, so launching needs no second deposit.
    const lamports = await connection.getMinimumBalanceForRentExemption(DATA_HEADER + elf.length);
    ixs.push(
      SystemProgram.createAccount({ fromPubkey: me, newAccountPubkey: buffer.publicKey, lamports, space: BUFFER_HEADER + elf.length, programId: LOADER }),
      loader([meta(buffer.publicKey, true), meta(helper.publicKey)], u32(0)),
    );
  }
  if (fees < UPLOAD_FEES / 2) ixs.push(SystemProgram.transfer({ fromPubkey: me, toPubkey: helper.publicKey, lamports: UPLOAD_FEES }));
  if (ixs.length) await send(connection, wallet, ixs, info ? [] : [buffer]);
}

function missingParts(elf: Uint8Array, data: Uint8Array) {
  const out: number[] = [];
  for (let at = 0; at < elf.length; at += PART)
    for (let i = at; i < Math.min(at + PART, elf.length); i++) if (elf[i] !== data[BUFFER_HEADER + i]) { out.push(at); break; }
  return out;
}

/** Step 2 (automatic): uploads, checks every byte, and hands the upload to the wallet. Can be stopped and continued. */
export async function upload(connection: Connection, { helper, buffer }: Helpers, owner: PublicKey, elf: Uint8Array, progress: (percent: number) => void, pause = 350) {
  const total = Math.ceil(elf.length / PART);
  for (let round = 0; ; round++) {
    const info = await connection.getAccountInfo(buffer.publicKey);
    if (!info) throw new Error("The upload space was not found. Start again.");
    const missing = missingParts(elf, info.data);
    progress(Math.floor(100 * (1 - missing.length / total)));
    if (!missing.length) {
      if (new PublicKey(info.data.slice(5, 37)).equals(owner)) return;
      const { blockhash, lastValidBlockHeight } = await connection.getLatestBlockhash("confirmed");
      const tx = new Transaction({ feePayer: helper.publicKey, blockhash, lastValidBlockHeight })
        .add(loader([meta(buffer.publicKey, true), meta(helper.publicKey, false, true), meta(owner)], u32(4)));
      tx.sign(helper);
      await confirm(connection, await connection.sendRawTransaction(tx.serialize()), lastValidBlockHeight);
      return;
    }
    if (round > 30) throw new Error("The upload is too slow right now. Press the button again to continue where it stopped.");
    const { blockhash, lastValidBlockHeight } = await connection.getLatestBlockhash("confirmed");
    let sent = 0;
    for (const at of missing) {
      const part = Buffer.from(elf.subarray(at, at + PART));
      const tx = new Transaction({ feePayer: helper.publicKey, blockhash, lastValidBlockHeight }).add(
        ComputeBudgetProgram.setComputeUnitLimit({ units: 10_000 }), ComputeBudgetProgram.setComputeUnitPrice({ microLamports: 50_000 }),
        loader([meta(buffer.publicKey, true), meta(helper.publicKey, false, true)], Buffer.concat([u32(1), u32(at), u64(part.length), part])));
      tx.sign(helper);
      try { await connection.sendRawTransaction(tx.serialize(), { skipPreflight: true, maxRetries: 5 }); sent++; } catch { await sleep(1500); }
      if (sent % 10 === 0) progress(Math.floor((100 * (total - missing.length + sent * 0.95)) / total));
      await sleep(pause);
    }
    await sleep(5000);
  }
}

/** Step 3 (wallet approves): starts the contract. The wallet becomes its upgrade key. */
export async function startContract(connection: Connection, wallet: Wallet, { helper, buffer }: Helpers, program: Keypair, elf: Uint8Array) {
  const me = wallet.publicKey;
  const [data] = PublicKey.findProgramAddressSync([program.publicKey.toBuffer()], LOADER);
  const lamports = await connection.getMinimumBalanceForRentExemption(PROGRAM_SIZE);
  await send(connection, wallet, [
    SystemProgram.createAccount({ fromPubkey: me, newAccountPubkey: program.publicKey, lamports, space: PROGRAM_SIZE, programId: LOADER }),
    loader([
      meta(me, true, true), meta(data, true), meta(program.publicKey, true), meta(buffer.publicKey, true),
      meta(SYSVAR_RENT_PUBKEY), meta(SYSVAR_CLOCK_PUBKEY), meta(SystemProgram.programId), meta(me, false, true),
    ], Buffer.concat([u32(2), u64(elf.length)])),
  ], [program]);
  await returnFees(connection, helper, me).catch(() => {});
}

/** Gives up an unfinished upload and returns the whole deposit to the wallet. */
export async function cancelUpload(connection: Connection, wallet: Wallet, { helper, buffer }: Helpers) {
  const me = wallet.publicKey;
  const info = await connection.getAccountInfo(buffer.publicKey);
  if (info) {
    const mine = new PublicKey(info.data.slice(5, 37)).equals(me);
    await send(connection, wallet, [loader([meta(buffer.publicKey, true), meta(me, true), meta(mine ? me : helper.publicKey, false, true)], u32(5))], mine ? [] : [helper]);
  }
  await returnFees(connection, helper, me).catch(() => {});
}

async function returnFees(connection: Connection, helper: Keypair, to: PublicKey) {
  const left = (await connection.getBalance(helper.publicKey)) - 5000;
  if (left <= 0) return;
  const { blockhash, lastValidBlockHeight } = await connection.getLatestBlockhash("confirmed");
  const tx = new Transaction({ feePayer: helper.publicKey, blockhash, lastValidBlockHeight }).add(SystemProgram.transfer({ fromPubkey: helper.publicKey, toPubkey: to, lamports: left }));
  tx.sign(helper);
  await connection.sendRawTransaction(tx.serialize());
}
