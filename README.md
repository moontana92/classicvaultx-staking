# CLASSICVAULTX staking contract

Status: written and tested on a simulated chain. NOT compiled for Solana yet, NOT deployed, NOT audited.

## What it does
- Visitors lock SOLC for 90 days. Only they can withdraw it, and they get the full amount back.
- The pool authority funds rewards in SOLC, SOL or both. Unfunded means rewards are 0.
- Rewards flow evenly over the period you choose (1 day to 2 years), shared by stake size, claimable at any time.
- If nobody is staking, the reward clock waits.

## What the pool authority can and cannot do
Can: fund rewards, pause new stakes, hand the role to another wallet (the new wallet must accept).
Cannot: withdraw stakes, take rewards back out, change the lock, stop claims or withdrawals.

Separate power: whoever holds the program's upgrade key can replace the contract's code. Tell stakers who holds it.

## Tests
`./test.sh` needs Rust. `test-shim` is used for tests only and never goes on-chain.
The program ID in `lib.rs` is a placeholder and must be replaced before deployment.
