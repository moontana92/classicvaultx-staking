# CLASSICVAULTX staking contract

Status: owner-only testing. NOT audited: do not open it to the public before an independent review.

- Stake a token for a fixed time and get it back with a fixed reward (defaults on the website: 7 days 15%, 14 days 25%, 30 days 35%).
- A pool stakes one token and pays one token, which can be the same or different.
- Every reward is set aside in full when the stake is made. If the budget cannot cover it, the stake is refused.
- New pools are "owner only" until the owner opens them.

The pool owner can: open or close the pool, change the offer for future stakes, withdraw budget that is not promised to anyone.
The pool owner cannot: touch stakes, change existing stakes, block withdrawals.
Separate power: whoever holds the program's upgrade key can replace the code.

Tests: `./test.sh` (needs Rust). `test-shim` is for tests only.
`web/`: the website's contract code and its end-to-end test.
Payouts: once a lock ends anyone can trigger the payout, but it always goes to the staker.
