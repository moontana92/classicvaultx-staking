// DEVNET-ONLY keys. They all come from one local file, so the same addresses are reused on every run.
// Never use these on mainnet.
import { createHash } from "node:crypto";
import { existsSync, readFileSync } from "node:fs";
import { Keypair } from "@solana/web3.js";

const file = new URL("./devnet-seed.txt", import.meta.url);
const seed = (process.env.DEVNET_TEST_SEED || (existsSync(file) ? readFileSync(file, "utf8") : "")).trim();
if (seed.length < 64) throw new Error("devnet-seed.txt is missing");
export const key = (label) => Keypair.fromSeed(createHash("sha256").update(`${seed}:${label}`).digest());
export const deployer = key("deployer");
export const program = key("program");
export const COINS = [
  { label: "tSOLC", name: "TEST Solana Classic", mint: key("mint:tSOLC") },
  { label: "tCVX", name: "TEST ClassicVaultX", mint: key("mint:tCVX") },
];
