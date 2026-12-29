//! Reward accounting, free of accounts and I/O so it can be tested on its own.
use anchor_lang::prelude::*;

use crate::StakingError;

/// Fixed-point scale. Large enough that a tiny rate over a huge stake does not round to nothing.
pub const SCALE: u128 = 1_000_000_000_000_000_000;

/// One reward asset (SOLC or SOL), paid out at a constant rate until `period_finish`.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Default, Debug, InitSpace, PartialEq)]
pub struct RewardStream {
    /// Raw units per second, times SCALE.
    pub rate: u128,
    pub period_finish: i64,
    pub last_update: i64,
    /// Rewards per staked raw unit since the beginning, times SCALE.
    pub acc_per_unit: u128,
    pub funded: u64,
    pub paid: u64,
}

impl RewardStream {
    /// Brings the stream up to `now`. While nobody is staked the clock is paused, so no reward is stranded.
    pub fn accrue(&mut self, now: i64, total_staked: u64) -> Result<()> {
        if now <= self.last_update {
            return Ok(());
        }
        if self.period_finish > self.last_update {
            if total_staked == 0 {
                let idle = now - self.last_update;
                self.period_finish = self.period_finish.checked_add(idle).ok_or(StakingError::Overflow)?;
            } else {
                let elapsed = (now.min(self.period_finish) - self.last_update) as u128;
                let added = self.rate.checked_mul(elapsed).ok_or(StakingError::Overflow)? / total_staked as u128;
                self.acc_per_unit = self.acc_per_unit.checked_add(added).ok_or(StakingError::Overflow)?;
            }
        }
        self.last_update = now;
        Ok(())
    }

    /// Adds `amount` and spreads it, plus what is still unpaid, over `duration` seconds from now.
    /// Call `accrue` first. A top-up may never lower a rate that stakers are already earning.
    pub fn fund(&mut self, now: i64, amount: u64, duration: i64) -> Result<()> {
        let active = now < self.period_finish;
        let leftover = if active {
            self.rate.checked_mul((self.period_finish - now) as u128).ok_or(StakingError::Overflow)?
        } else {
            0
        };
        let budget = (amount as u128)
            .checked_mul(SCALE)
            .and_then(|v| v.checked_add(leftover))
            .ok_or(StakingError::Overflow)?;
        let rate = budget / duration as u128;
        require!(rate > 0, StakingError::AmountTooSmall);
        require!(!active || rate >= self.rate, StakingError::RateWouldDrop);
        self.rate = rate;
        self.last_update = now;
        self.period_finish = now.checked_add(duration).ok_or(StakingError::Overflow)?;
        self.funded = self.funded.checked_add(amount).ok_or(StakingError::Overflow)?;
        Ok(())
    }

    /// Settles a position and returns what to pay it. `checkpoint` moves to the current accumulator.
    pub fn settle(&mut self, staked: u64, checkpoint: &mut u128) -> Result<u64> {
        let delta = self.acc_per_unit.checked_sub(*checkpoint).ok_or(StakingError::Overflow)?;
        let owed = (staked as u128).checked_mul(delta).ok_or(StakingError::Overflow)? / SCALE;
        let owed = u64::try_from(owed).map_err(|_| StakingError::Overflow)?;
        *checkpoint = self.acc_per_unit;
        self.paid = self.paid.checked_add(owed).ok_or(StakingError::Overflow)?;
        // Can only fail if the accounting is wrong; it stops one asset being overpaid.
        require!(self.paid <= self.funded, StakingError::RewardShortfall);
        Ok(owed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self, max: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % max.max(1)
        }
    }

    /// Random stakes, exits, claims and top-ups: never overpays, never errors, and pays out nearly everything.
    #[test]
    fn random_sequences_stay_solvent() {
        for seed in 1..=3000u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let mut s = RewardStream::default();
            let mut positions: Vec<(u64, u128)> = vec![];
            let mut total = 0u64;
            let mut now = 1_700_000_000i64;
            for _ in 0..80 {
                now += rng.next(12 * 86_400) as i64;
                s.accrue(now, total).unwrap();
                match rng.next(5) {
                    0 | 1 => {
                        let scale = 10u64.pow(rng.next(15) as u32);
                        let amount = 1 + rng.next(scale);
                        total += amount;
                        positions.push((amount, s.acc_per_unit));
                    }
                    2 if !positions.is_empty() => {
                        let i = rng.next(positions.len() as u64) as usize;
                        let (amount, mut cp) = positions.swap_remove(i);
                        s.settle(amount, &mut cp).unwrap();
                        total -= amount;
                    }
                    3 if !positions.is_empty() => {
                        let i = rng.next(positions.len() as u64) as usize;
                        let (amount, cp) = &mut positions[i];
                        s.settle(*amount, cp).unwrap();
                    }
                    _ => {
                        let before = s;
                        let amount = 1 + rng.next(1_000_000_000_000);
                        let days = 1 + rng.next(365) as i64;
                        if s.fund(now, amount, days * 86_400).is_err() {
                            s = before; // a rejected top-up changes nothing on-chain either
                        }
                    }
                }
                assert!(s.paid <= s.funded);
            }
            positions.push((1_000_000, s.acc_per_unit));
            total += 1_000_000;
            now = now.max(s.period_finish) + 1;
            s.accrue(now, total).unwrap();
            for (amount, mut cp) in positions {
                s.settle(amount, &mut cp).unwrap();
            }
            assert!(s.paid <= s.funded);
            assert!(s.funded - s.paid < 200, "seed {seed}: {} left of {}", s.funded - s.paid, s.funded);
        }
    }

    #[test]
    fn top_up_cannot_slow_rewards_down() {
        let mut s = RewardStream::default();
        s.fund(0, 1_000_000, 86_400).unwrap();
        assert!(s.fund(10, 1, 86_400 * 365).is_err());
    }
}
