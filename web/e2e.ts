// Full run of the website's code against the compiled contract on a local node with mainnet's rules.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { Connection, Keypair, LAMPORTS_PER_SOL, PublicKey, SystemProgram, Transaction } from "@solana/web3.js";
import { createAssociatedTokenAccountInstruction, createInitializeMint2Instruction, createMintToInstruction, getAssociatedTokenAddressSync, getMintLen, NATIVE_MINT, TOKEN_2022_PROGRAM_ID, TOKEN_PROGRAM_ID } from "@solana/spl-token";
import * as L from "./launch";
import * as S from "./staking";

const connection = new Connection("http://127.0.0.1:8899", "confirmed");
const walletOf = (k: Keypair): S.Wallet => ({
  publicKey: k.publicKey,
  sendTransaction: async (tx, c, o) => { tx.sign(k, ...(o?.signers ?? [])); return c.sendRawTransaction(tx.serialize()); },
});
async function fund(k: Keypair, sol: number) {
  const signature = await connection.requestAirdrop(k.publicKey, sol * LAMPORTS_PER_SOL);
  await connection.confirmTransaction({ signature, ...(await connection.getLatestBlockhash()) });
}
const fails = async (p: Promise<unknown>, text: RegExp) => assert.match(await p.then(() => "it worked", S.explain), text);
const step = (t: string) => console.log("ok:", t);

const [owner, visitor, bot, minter] = [0, 0, 0, 0].map(() => Keypair.generate());
for (const [k, n] of [[owner, 20], [visitor, 5], [bot, 1], [minter, 5]] as const) await fund(k, n);
const [O, V, B, M] = [owner, visitor, bot, minter].map(walletOf);

// 1. Launch, with an interruption and a cancelled attempt. (A random address: this only proves the launch itself.)
const elf = new Uint8Array(readFileSync(process.argv[2]));
const spare = Keypair.generate();
const h = await L.helpersFrom(new Uint8Array(64).fill(7), elf);
const cost = await L.launchCost(connection, elf);
const start = await connection.getBalance(owner.publicKey);
await L.startUpload(connection, O, h, elf);
await L.cancelUpload(connection, O, h);
await new Promise((r) => setTimeout(r, 2000));
assert(start - (await connection.getBalance(owner.publicKey)) < 100_000);
step("a cancelled launch returns the deposit");
await L.startUpload(connection, O, h, elf);
let seen = 0;
await L.upload(connection, h, owner.publicKey, elf, (p) => { if (p > 40) throw new Error("stopped by test"); }, 5).catch(() => seen++);
assert.equal(seen, 1);
await L.startUpload(connection, O, h, elf);
await L.upload(connection, h, owner.publicKey, elf, () => {}, 5);
await L.startContract(connection, O, h, spare, elf);
await new Promise((r) => setTimeout(r, 2000));
assert(await L.isLaunched(connection, spare.publicKey));
const spent = start - (await connection.getBalance(owner.publicKey));
assert(spent <= cost.deposit + cost.fees && spent > cost.deposit * 0.99, `spent ${spent}, promised ${cost.deposit}+${cost.fees}`);
step(`an interrupted launch continues and finishes; it cost ${spent / LAMPORTS_PER_SOL} SOL, estimate was ${(cost.deposit + cost.fees) / LAMPORTS_PER_SOL}`);

// 2. Pools for every kind of pair.
const coin = async (symbol: string, program: PublicKey, decimals: number): Promise<S.Coin> => {
  const mint = Keypair.generate(), space = getMintLen([]);
  await S.send(connection, M, [
    SystemProgram.createAccount({ fromPubkey: minter.publicKey, newAccountPubkey: mint.publicKey, space, lamports: await connection.getMinimumBalanceForRentExemption(space), programId: program }),
    createInitializeMint2Instruction(mint.publicKey, decimals, minter.publicKey, null, program),
    ...[owner, visitor].flatMap((k) => { const a = getAssociatedTokenAddressSync(mint.publicKey, k.publicKey, true, program); return [createAssociatedTokenAccountInstruction(minter.publicKey, a, k.publicKey, mint.publicKey, program), createMintToInstruction(mint.publicKey, a, minter.publicKey, 1_000_000n * 10n ** BigInt(decimals), [], program)]; }),
  ], [mint]);
  return { symbol, mint: mint.publicKey, program, decimals };
};
const SOLC = await coin("SOLC", TOKEN_2022_PROGRAM_ID, 6), BONK = await coin("BONK", TOKEN_PROGRAM_ID, 5);
const SOL: S.Coin = { symbol: "SOL", mint: NATIVE_MINT, program: TOKEN_PROGRAM_ID, decimals: 9 };
const terms = [{ seconds: 60, bps: 1500 }, { seconds: 61, bps: 2500 }, { seconds: 62, bps: 3500 }];
const setups: [S.Coin, S.Coin, string, string][] = [[SOLC, SOLC, "1", "1000"], [SOLC, SOL, "0.00001", "1"], [SOL, SOLC, "100000", "100000"], [SOL, SOL, "1", "1"], [BONK, SOLC, "0.01", "100"]];
for (const [s, e, price, budget] of setups) {
  await S.send(connection, O, S.createPool(owner.publicKey, s, e, S.toPrice(price, s, e)!, terms));
  await S.send(connection, O, S.addBudget(owner.publicKey, { address: S.poolAddress(s, e, owner.publicKey), earn: e }, S.toRaw(budget, e.decimals)!));
}
const pairs = [SOLC, SOL, BONK].flatMap((s) => [SOLC, SOL].map((e) => [s, e] as [S.Coin, S.Coin]));
let pools = await S.loadPools(connection, owner.publicKey, pairs);
assert.equal(pools.length, 5);
for (const [i, p] of pools.entries()) { assert.equal(p.access, "owner"); assert.deepEqual(p.terms, terms); assert(p.freeBudget > 0n, String(i)); }
step("five pools created, funded and read back");

// 3. Owner only, then open.
const find = (s: S.Coin, e: S.Coin) => pools.find((p) => p.stake === s && p.earn === e)!;
await fails(S.stake(connection, visitor.publicKey, find(SOLC, SOLC), 1_000_000n, 0).then((i) => S.send(connection, V, i)), /test mode/);
const amounts: [S.Coin, S.Coin, bigint, bigint][] = [[SOLC, SOLC, 100_000_000n, 15_000_000n], [SOLC, SOL, 1_000_000_000n, 1_500_000n], [SOL, SOLC, 100_000_000n, 1_500_000_000n], [SOL, SOL, 100_000_000n, 15_000_000n], [BONK, SOLC, 100_000_000n, 1_500_000n]];
for (const [s, e, amount] of amounts) await S.send(connection, O, await S.stake(connection, owner.publicKey, find(s, e), amount, 0));
step("the owner can stake in test mode, a visitor cannot");
await S.send(connection, O, S.setAccess(owner.publicKey, find(SOLC, SOLC), "open"));
await S.send(connection, V, await S.stake(connection, visitor.publicKey, find(SOLC, SOLC), 200_000_000n, 1));
await fails(S.stake(connection, visitor.publicKey, find(SOLC, SOLC), 900_000_000_000n, 1).then((i) => S.send(connection, V, i)), /budget is too small/);
const mine = await S.loadPositions(connection, pools, owner.publicKey);
assert.equal(mine.length, 5);
for (const [s, e, amount, reward] of amounts) { const p = mine.find((x) => x.pool.equals(find(s, e).address))!; assert.deepEqual([p.amount, p.reward], [amount, reward]); }
await fails(S.send(connection, O, S.payOut(owner.publicKey, find(SOLC, SOLC), mine[0])), /still locked/);
step("rewards match the screen, and early withdrawal is refused");

// 4. After the lock: the owner withdraws, and a bot pays the visitor.
pools = await S.loadPools(connection, owner.publicKey, pairs);
const until = Math.max(...mine.map((p) => p.unlockAt)) + 4;
for (;;) { const t = await connection.getBlockTime(await connection.getSlot("confirmed")); if (t && t >= until) break; await new Promise((r) => setTimeout(r, 1500)); }
for (const p of mine) {
  const pool = pools.find((x) => x.address.equals(p.pool))!;
  const before = [await S.loadBalance(connection, pool.stake, owner.publicKey), await S.loadBalance(connection, pool.earn, owner.publicKey)];
  await S.send(connection, O, S.payOut(owner.publicKey, pool, p));
  const got = [await S.loadBalance(connection, pool.stake, owner.publicKey), await S.loadBalance(connection, pool.earn, owner.publicKey)].map((v, i) => v - before[i]);
  const want = pool.stake === pool.earn ? [p.amount + p.reward, p.amount + p.reward] : [p.amount, p.reward];
  got.forEach((g, i) => { const slack = [pool.stake, pool.earn][i].symbol === "SOL" ? 5_000_000n : 0n; assert(g >= want[i] - 100_000n * (slack ? 1n : 0n) && g <= want[i] + slack, `${pool.stake.symbol}/${pool.earn.symbol}: got ${g}, wanted ${want[i]}`); });
}
step("the owner got every stake and reward back, SOL as normal SOL");
const [theirs] = await S.loadPositions(connection, pools, visitor.publicKey);
const had = await S.loadBalance(connection, SOLC, visitor.publicKey);
await new Promise((r) => setTimeout(r, 3000));
await S.send(connection, B, S.payOut(bot.publicKey, find(SOLC, SOLC), theirs));
assert.equal((await S.loadBalance(connection, SOLC, visitor.publicKey)) - had, 250_000_000n);
step("a bot can trigger the visitor's payout, and the visitor receives it");

// 5. The owner takes back the unused budget.
pools = await S.loadPools(connection, owner.publicKey, pairs);
for (const p of pools) { assert.deepEqual([p.totalStaked, p.reserved], [0n, 0n]); await S.send(connection, O, S.withdrawBudget(owner.publicKey, p, p.freeBudget)); }
for (const p of await S.loadPools(connection, owner.publicKey, pairs)) assert.equal(p.freeBudget, 0n);
step("the unused budget goes back to the owner");
console.log("ALL WEBSITE TESTS PASSED");
