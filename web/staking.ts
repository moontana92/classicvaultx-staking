// Talks to the CLASSICVAULTX staking contract. Used by the website, the automatic payout job and the tests.
import {
  ComputeBudgetProgram, Connection, Keypair, PublicKey, SystemProgram, Transaction, TransactionInstruction,
} from "@solana/web3.js";
import {
  ASSOCIATED_TOKEN_PROGRAM_ID, createAssociatedTokenAccountIdempotentInstruction, createCloseAccountInstruction,
  createSyncNativeInstruction, createTransferCheckedInstruction, getAssociatedTokenAddressSync, NATIVE_MINT,
} from "@solana/spl-token";

export const PROGRAM_ID = new PublicKey("7JDTm5VUp6197ZPWoeXSSe6Ra6qKf6o1cZYDSQt8D6h7");

export type Coin = { symbol: string; mint: PublicKey; program: PublicKey; decimals: number };
export type Term = { seconds: number; bps: number };
export type Access = "closed" | "owner" | "open";
export type Pool = {
  address: PublicKey; stake: Coin; earn: Coin; authority: PublicKey; access: Access; price: bigint; terms: Term[];
  totalStaked: bigint; reserved: bigint; freeBudget: bigint;
};
export type Position = {
  address: PublicKey; pool: PublicKey; owner: PublicKey; id: bigint; amount: bigint; reward: bigint; stakedAt: number; unlockAt: number;
};
/** What a wallet must be able to do. Phantom through the wallet adapter fits, and so does a Keypair in tests. */
export type Wallet = {
  publicKey: PublicKey;
  sendTransaction: (tx: Transaction, connection: Connection, options?: { signers?: Keypair[] }) => Promise<string>;
};

const DISC = {
  initializePool: [95, 180, 10, 172, 84, 174, 232, 40],
  stake: [206, 176, 202, 18, 200, 209, 179, 108],
  unstake: [90, 95, 107, 42, 205, 124, 50, 225],
  withdraw: [63, 165, 94, 96, 206, 196, 176, 148],
  setAccess: [184, 66, 183, 126, 28, 4, 110, 14],
  setOffer: [230, 220, 7, 113, 40, 254, 223, 140],
};
const POOL_DISC = [241, 154, 109, 4, 17, 177, 109, 188];
const POSITION_DISC = [170, 188, 143, 228, 122, 64, 247, 208];
const ACCESS: Access[] = ["closed", "owner", "open"];
export const SAME_TOKEN_PRICE = 1_000_000_000n;

const enc = new TextEncoder();
const pda = (...parts: Uint8Array[]) => PublicKey.findProgramAddressSync(parts, PROGRAM_ID)[0];
const u64 = (v: bigint) => { const b = new Uint8Array(8); new DataView(b.buffer).setBigUint64(0, v, true); return b; };
const u16 = (v: number) => { const b = new Uint8Array(2); new DataView(b.buffer).setUint16(0, v, true); return b; };
const join = (...parts: ArrayLike<number>[]) => Buffer.from(parts.flatMap((p) => Array.from(p)));
const meta = (pubkey: PublicKey, isWritable = false, isSigner = false) => ({ pubkey, isWritable, isSigner });
const same = (a: Uint8Array, b: number[]) => b.every((v, i) => a[i] === v);

export const poolAddress = (stake: Coin, earn: Coin, creator: PublicKey) =>
  pda(enc.encode("pool"), stake.mint.toBytes(), earn.mint.toBytes(), creator.toBytes());
const vault = (name: "stake_vault" | "reward_vault", pool: PublicKey) => pda(enc.encode(name), pool.toBytes());
const stakerAddress = (pool: PublicKey, owner: PublicKey) => pda(enc.encode("staker"), pool.toBytes(), owner.toBytes());
const positionAddress = (pool: PublicKey, owner: PublicKey, id: bigint) =>
  pda(enc.encode("position"), pool.toBytes(), owner.toBytes(), u64(id));
const ata = (coin: Coin, owner: PublicKey) => getAssociatedTokenAddressSync(coin.mint, owner, true, coin.program);
const isSol = (coin: Coin) => coin.mint.equals(NATIVE_MINT);

// ---------- numbers ----------
/** "1.5" -> raw units. Returns null for anything that is not a plain positive amount. */
export function toRaw(text: string, decimals: number): bigint | null {
  const m = /^(\d{0,15})(?:[.,](\d*))?$/.exec(text.trim());
  if (!m || (!m[1] && !m[2]) || (m[2] ?? "").length > decimals) return null;
  const raw = BigInt((m[1] || "0") + (m[2] ?? "").padEnd(decimals, "0"));
  return raw > 0n && raw < 1n << 64n ? raw : null;
}
export function fromRaw(raw: bigint, decimals: number): string {
  const s = raw.toString().padStart(decimals + 1, "0");
  const whole = s.slice(0, s.length - decimals).replace(/\B(?=(\d{3})+$)/g, ",");
  const part = s.slice(s.length - decimals).replace(/0+$/, "");
  return part ? `${whole}.${part}` : whole;
}
/** "1 stake coin is worth X earn coins" -> contract price. */
export function toPrice(text: string, stake: Coin, earn: Coin): bigint | null {
  const m = /^(\d{0,12})(?:[.,](\d{0,18}))?$/.exec(text.trim());
  if (!m || (!m[1] && !m[2])) return null;
  const frac = m[2] ?? "";
  const top = BigInt((m[1] || "0") + frac) * 10n ** BigInt(earn.decimals) * SAME_TOKEN_PRICE;
  const price = top / (10n ** BigInt(frac.length) * 10n ** BigInt(stake.decimals));
  return price > 0n && price < 1n << 64n ? price : null;
}
export const rewardFor = (amount: bigint, price: bigint, bps: number) => ((amount * price) / SAME_TOKEN_PRICE) * BigInt(bps) / 10_000n;

// ---------- reading ----------
function parsePool(address: PublicKey, data: Uint8Array, stake: Coin, earn: Coin, vaultBalance: bigint): Pool {
  if (!same(data, POOL_DISC)) throw new Error("Unexpected pool data");
  const v = new DataView(data.buffer, data.byteOffset, data.byteLength);
  let at = 8;
  const key = () => new PublicKey(data.slice(at, (at += 32)));
  const authority = key(); key(); key(); key();
  const access = ACCESS[data[at++]];
  const price = v.getBigUint64(at, true); at += 8;
  const terms = [0, 1, 2].map(() => { const t = { seconds: Number(v.getBigInt64(at, true)), bps: v.getUint16(at + 8, true) }; at += 10; return t; });
  const totalStaked = v.getBigUint64(at, true), reserved = v.getBigUint64(at + 8, true);
  return { address, stake, earn, authority, access, price, terms, totalStaked, reserved, freeBudget: vaultBalance > reserved ? vaultBalance - reserved : 0n };
}

/** Finds which of the possible stake/earn pairs have a pool, without needing an indexer. */
export async function loadPools(connection: Connection, creator: PublicKey, pairs: [Coin, Coin][]): Promise<Pool[]> {
  const addresses = pairs.map(([s, e]) => poolAddress(s, e, creator));
  const infos = await many(connection, addresses.flatMap((a) => [a, vault("reward_vault", a)]));
  return pairs.flatMap(([stake, earn], i) => {
    const pool = infos[i * 2], reward = infos[i * 2 + 1];
    if (!pool || !reward || !pool.owner.equals(PROGRAM_ID)) return [];
    return [parsePool(addresses[i], pool.data, stake, earn, new DataView(reward.data.buffer, reward.data.byteOffset).getBigUint64(64, true))];
  });
}

export async function loadPositions(connection: Connection, pools: Pool[], owner: PublicKey): Promise<Position[]> {
  const stakers = await many(connection, pools.map((p) => stakerAddress(p.address, owner)));
  const addresses = pools.flatMap((p, i) => {
    const s = stakers[i];
    const count = s ? Number(new DataView(s.data.buffer, s.data.byteOffset).getBigUint64(8, true)) : 0;
    return Array.from({ length: count }, (_, id) => positionAddress(p.address, owner, BigInt(id)));
  });
  const infos = await many(connection, addresses);
  return infos.flatMap((info, i) => (info ? [parsePosition(addresses[i], info.data)] : []));
}

export function parsePosition(address: PublicKey, data: Uint8Array): Position {
  if (!same(data, POSITION_DISC)) throw new Error("Unexpected stake data");
  const v = new DataView(data.buffer, data.byteOffset, data.byteLength);
  return {
    address, pool: new PublicKey(data.slice(8, 40)), owner: new PublicKey(data.slice(40, 72)), id: v.getBigUint64(72, true),
    amount: v.getBigUint64(80, true), reward: v.getBigUint64(88, true),
    stakedAt: Number(v.getBigInt64(96, true)), unlockAt: Number(v.getBigInt64(104, true)),
  };
}

export async function loadBalance(connection: Connection, coin: Coin, owner: PublicKey): Promise<bigint> {
  if (isSol(coin)) return BigInt(await connection.getBalance(owner));
  const info = await connection.getAccountInfo(ata(coin, owner));
  return info ? new DataView(info.data.buffer, info.data.byteOffset).getBigUint64(64, true) : 0n;
}

async function many(connection: Connection, keys: PublicKey[]) {
  const out = [];
  for (let i = 0; i < keys.length; i += 100) out.push(...(await connection.getMultipleAccountsInfo(keys.slice(i, i + 100))));
  return out;
}

// ---------- instructions ----------
const run = (keys: ReturnType<typeof meta>[], data: Buffer) => new TransactionInstruction({ programId: PROGRAM_ID, keys, data });
const encodeTerms = (terms: Term[]) => {
  if (terms.length !== 3) throw new Error("Exactly three lock times are needed");
  return terms.flatMap((t) => [...u64(BigInt(t.seconds)), ...u16(t.bps)]);
};

export function createPool(me: PublicKey, stake: Coin, earn: Coin, price: bigint, terms: Term[]) {
  const pool = poolAddress(stake, earn, me);
  return [run([
    meta(me, true, true), meta(stake.mint), meta(earn.mint), meta(pool, true), meta(vault("stake_vault", pool), true),
    meta(vault("reward_vault", pool), true), meta(stake.program), meta(earn.program), meta(SystemProgram.programId),
  ], join(DISC.initializePool, u64(price), encodeTerms(terms)))];
}

export function addBudget(me: PublicKey, pool: Pick<Pool, "address" | "earn">, amount: bigint) {
  const to = vault("reward_vault", pool.address);
  if (isSol(pool.earn)) return [SystemProgram.transfer({ fromPubkey: me, toPubkey: to, lamports: amount }), createSyncNativeInstruction(to, pool.earn.program)];
  return [createTransferCheckedInstruction(ata(pool.earn, me), pool.earn.mint, to, me, amount, pool.earn.decimals, [], pool.earn.program)];
}

export function withdrawBudget(me: PublicKey, pool: Pool, amount: bigint) {
  const mine = ata(pool.earn, me);
  return [
    createAssociatedTokenAccountIdempotentInstruction(me, mine, me, pool.earn.mint, pool.earn.program),
    run([meta(me, false, true), meta(pool.address), meta(pool.earn.mint), meta(vault("reward_vault", pool.address), true), meta(mine, true), meta(pool.earn.program)],
      join(DISC.withdraw, u64(amount))),
    ...(isSol(pool.earn) ? [createCloseAccountInstruction(mine, me, me, [], pool.earn.program)] : []),
  ];
}

export const setAccess = (me: PublicKey, pool: Pool, access: Access) =>
  [run([meta(me, false, true), meta(pool.address, true)], join(DISC.setAccess, [ACCESS.indexOf(access)]))];
export const setOffer = (me: PublicKey, pool: Pool, price: bigint, terms: Term[]) =>
  [run([meta(me, false, true), meta(pool.address, true)], join(DISC.setOffer, u64(price), encodeTerms(terms)))];

export async function stake(connection: Connection, me: PublicKey, pool: Pool, amount: bigint, term: number) {
  const staker = stakerAddress(pool.address, me);
  const info = await connection.getAccountInfo(staker);
  const id = info ? new DataView(info.data.buffer, info.data.byteOffset).getBigUint64(8, true) : 0n;
  const from = ata(pool.stake, me);
  const t = pool.terms[term];
  const wrap = isSol(pool.stake) ? [
    createAssociatedTokenAccountIdempotentInstruction(me, from, me, pool.stake.mint, pool.stake.program),
    SystemProgram.transfer({ fromPubkey: me, toPubkey: from, lamports: amount }),
    createSyncNativeInstruction(from, pool.stake.program),
  ] : [];
  return [
    ...wrap,
    run([
      meta(me, true, true), meta(pool.address, true), meta(pool.stake.mint), meta(vault("stake_vault", pool.address), true),
      meta(vault("reward_vault", pool.address)), meta(from, true), meta(staker, true), meta(positionAddress(pool.address, me, id), true),
      meta(pool.stake.program), meta(SystemProgram.programId),
    ], join(DISC.stake, u64(amount), [term], u64(BigInt(t.seconds)), u64(rewardFor(amount, pool.price, t.bps)))),
    ...(isSol(pool.stake) ? [createCloseAccountInstruction(from, me, me, [], pool.stake.program)] : []),
  ];
}

/** `caller` pays the network fee; everything goes to `position.owner`. SOL arrives as normal SOL only when the owner calls it. */
export function payOut(caller: PublicKey, pool: Pool, position: Position) {
  const owner = position.owner;
  const stakeTo = ata(pool.stake, owner), earnTo = ata(pool.earn, owner);
  const wrapped = [pool.stake, pool.earn].find(isSol);
  return [
    createAssociatedTokenAccountIdempotentInstruction(caller, stakeTo, owner, pool.stake.mint, pool.stake.program, ASSOCIATED_TOKEN_PROGRAM_ID),
    ...(earnTo.equals(stakeTo) ? [] : [createAssociatedTokenAccountIdempotentInstruction(caller, earnTo, owner, pool.earn.mint, pool.earn.program, ASSOCIATED_TOKEN_PROGRAM_ID)]),
    run([
      meta(caller, false, true), meta(owner, true), meta(pool.address, true), meta(position.address, true), meta(pool.stake.mint), meta(pool.earn.mint),
      meta(vault("stake_vault", pool.address), true), meta(vault("reward_vault", pool.address), true), meta(stakeTo, true), meta(earnTo, true),
      meta(pool.stake.program), meta(pool.earn.program),
    ], join(DISC.unstake)),
    ...(wrapped && caller.equals(owner) ? [createCloseAccountInstruction(ata(wrapped, owner), owner, owner, [], wrapped.program)] : []),
  ];
}

// ---------- sending ----------
const MESSAGES: Record<number, string> = {
  6000: "Only the pool owner can do this.",
  6001: "This pool is closed for new stakes.",
  6002: "This pool is in test mode. Only its owner can stake.",
  6003: "This stake is still locked.",
  6004: "The amount is too small.",
  6005: "The offer changed. Refresh the page and check it again.",
  6006: "The reward budget is too small for this.",
  6007: "The rate, price or lock time is not valid.",
  6008: "This token cannot be used for staking.",
};

export function explain(error: unknown): string {
  const text = error instanceof Error ? error.message : typeof error === "string" ? error : JSON.stringify(error);
  const code = /"Custom":\s*(\d+)/.exec(text) ?? /custom program error: 0x([0-9a-f]+)/i.exec(text);
  if (code) {
    const n = code[0].startsWith("custom") ? parseInt(code[1], 16) : Number(code[1]);
    if (MESSAGES[n]) return MESSAGES[n];
    if (n === 1) return "Not enough tokens or SOL in the wallet.";
  }
  if (/reject|denied|cancel/i.test(text)) return "You cancelled it in your wallet. Nothing was sent.";
  if (/insufficient|no record of a prior credit/i.test(text)) return "Not enough SOL in the wallet.";
  if (/AccountNotFound|could not find account/i.test(text)) return "This wallet has none of that token or no SOL.";
  if (/403|429|failed to fetch/i.test(text)) return "The Solana connection is busy. Try again in a moment.";
  return text.slice(0, 220);
}

/** Tests the transaction first, so a wallet never asks to approve something that would fail. */
export async function send(connection: Connection, wallet: Wallet, instructions: TransactionInstruction[], signers: Keypair[] = []): Promise<string> {
  const { blockhash, lastValidBlockHeight } = await connection.getLatestBlockhash("confirmed");
  // The slightly random fee keeps two equal actions in a row from counting as one transaction.
  const tx = new Transaction({ feePayer: wallet.publicKey, blockhash, lastValidBlockHeight }).add(
    ComputeBudgetProgram.setComputeUnitLimit({ units: 300_000 }), ComputeBudgetProgram.setComputeUnitPrice({ microLamports: 20_000 + Math.floor(Math.random() * 5_000) }), ...instructions);
  const test = await connection.simulateTransaction(tx);
  if (test.value.err) throw new Error(JSON.stringify(test.value.err) + " " + (test.value.logs ?? []).filter((l) => /insufficient/i.test(l)).join(" "));
  const signature = await wallet.sendTransaction(tx, connection, { signers });
  await confirm(connection, signature, lastValidBlockHeight);
  return signature;
}

export async function confirm(connection: Connection, signature: string, lastValidBlockHeight: number) {
  for (;;) {
    const status = (await connection.getSignatureStatuses([signature])).value[0];
    if (status?.err) throw new Error(JSON.stringify(status.err));
    if (status?.confirmationStatus === "confirmed" || status?.confirmationStatus === "finalized") return;
    if (!status && (await connection.getBlockHeight("confirmed")) > lastValidBlockHeight + 10)
      throw new Error("Solana did not confirm it in time. Check your wallet history before trying again.");
    await new Promise((r) => setTimeout(r, 1500));
  }
}
