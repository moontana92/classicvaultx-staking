//! CLASSICVAULTX staking: lock a token for a fixed time, get it back with a fixed reward.
//!
//! Every reward is set aside in full when the stake is made. If the reward budget cannot cover it, the stake is refused.
//! So one staker is never paid from another staker's deposit, and a promised reward cannot be taken back.
//!
//! The pool authority can: choose who may stake, set terms for FUTURE stakes, withdraw budget that is not promised to anyone.
//! Nobody can: withdraw someone else's stake, change an existing stake's lock or reward, or stop withdrawals.
//! NOT AUDITED. Do not use with real money before an independent review.
use anchor_lang::prelude::*;
use anchor_spl::token_2022::spl_token_2022::{
    extension::{BaseStateWithExtensions, ExtensionType, StateWithExtensions},
    state::Mint as MintState,
};
use anchor_spl::token_interface::{self, Mint, TokenAccount, TokenInterface, TransferChecked};

declare_id!("7JDTm5VUp6197ZPWoeXSSe6Ra6qKf6o1cZYDSQt8D6h7");

pub const MIN_LOCK_SECONDS: i64 = 60;
pub const MAX_LOCK_SECONDS: i64 = 365 * 86_400;
pub const BPS: u128 = 10_000;
/// `price` is how many raw reward units one billion raw staked units are worth.
pub const PRICE_UNIT: u128 = 1_000_000_000;

#[program]
pub mod classicvaultx_staking {
    use super::*;

    /// New pools start as "owner only". The address depends on the creator, so nobody can take yours first.
    pub fn initialize_pool(ctx: Context<InitializePool>, price: u64, terms: [Term; 3]) -> Result<()> {
        check_mint(&ctx.accounts.stake_mint.to_account_info())?;
        check_mint(&ctx.accounts.reward_mint.to_account_info())?;
        check_offer(price, &terms)?;
        let creator = ctx.accounts.authority.key();
        ctx.accounts.pool.set_inner(Pool {
            authority: creator,
            creator,
            pending_authority: None,
            stake_mint: ctx.accounts.stake_mint.key(),
            reward_mint: ctx.accounts.reward_mint.key(),
            access: Access::OwnerOnly,
            price,
            terms,
            total_staked: 0,
            reserved_rewards: 0,
            bump: ctx.bumps.pool,
        });
        Ok(())
    }

    /// `lock_seconds` and `min_reward` are what the staker saw on screen; if the offer changed since, nothing happens.
    pub fn stake(ctx: Context<Stake>, amount: u64, term: u8, lock_seconds: i64, min_reward: u64) -> Result<()> {
        let pool = &ctx.accounts.pool;
        match pool.access {
            Access::Open => {}
            Access::OwnerOnly => {
                require_keys_eq!(ctx.accounts.owner.key(), pool.authority, StakingError::OwnerOnly)
            }
            Access::Closed => return err!(StakingError::Closed),
        }
        require!(amount > 0, StakingError::AmountTooSmall);
        let chosen = *pool.terms.get(term as usize).ok_or(StakingError::OfferChanged)?;
        require!(chosen.seconds == lock_seconds, StakingError::OfferChanged);
        let reward = reward_for(amount, pool.price, chosen.bps)?;
        require!(reward > 0, StakingError::AmountTooSmall);
        require!(reward >= min_reward, StakingError::OfferChanged);
        require!(reward <= free_budget(ctx.accounts.reward_vault.amount, pool)?, StakingError::BudgetUsedUp);

        let before = ctx.accounts.stake_vault.amount;
        token_interface::transfer_checked(
            CpiContext::new(
                ctx.accounts.stake_token_program.to_account_info(),
                TransferChecked {
                    from: ctx.accounts.owner_stake_token.to_account_info(),
                    mint: ctx.accounts.stake_mint.to_account_info(),
                    to: ctx.accounts.stake_vault.to_account_info(),
                    authority: ctx.accounts.owner.to_account_info(),
                },
            ),
            amount,
            ctx.accounts.stake_mint.decimals,
        )?;
        ctx.accounts.stake_vault.reload()?;
        require!(ctx.accounts.stake_vault.amount.checked_sub(before) == Some(amount), StakingError::UnexpectedTransfer);

        let pool = &mut ctx.accounts.pool;
        pool.total_staked = pool.total_staked.checked_add(amount).ok_or(StakingError::Overflow)?;
        pool.reserved_rewards = pool.reserved_rewards.checked_add(reward).ok_or(StakingError::Overflow)?;
        let staker = &mut ctx.accounts.staker;
        let id = staker.next_id;
        staker.next_id = id.checked_add(1).ok_or(StakingError::Overflow)?;
        let now = Clock::get()?.unix_timestamp;
        let unlock_at = now.checked_add(chosen.seconds).ok_or(StakingError::Overflow)?;
        ctx.accounts.position.set_inner(Position {
            pool: pool.key(),
            owner: ctx.accounts.owner.key(),
            id,
            amount,
            reward,
            staked_at: now,
            unlock_at,
        });
        emit!(Staked { pool: pool.key(), owner: ctx.accounts.owner.key(), id, amount, reward, unlock_at });
        Ok(())
    }

    /// Returns the stake and its reward once the lock is over. Works whatever the pool's access setting is.
    /// Anyone may call this, so payouts can be automatic, but everything goes to the staker:
    /// tokens to the staker's own standard token accounts, account rent to the staker's wallet.
    pub fn unstake(ctx: Context<Unstake>) -> Result<()> {
        let (amount, reward) = (ctx.accounts.position.amount, ctx.accounts.position.reward);
        require!(Clock::get()?.unix_timestamp >= ctx.accounts.position.unlock_at, StakingError::StillLocked);

        let pool = &mut ctx.accounts.pool;
        pool.total_staked = pool.total_staked.checked_sub(amount).ok_or(StakingError::Overflow)?;
        pool.reserved_rewards = pool.reserved_rewards.checked_sub(reward).ok_or(StakingError::Overflow)?;
        let a = &ctx.accounts;
        a.pool.pay(&a.pool.to_account_info(), &a.stake_token_program, &a.stake_vault, &a.stake_mint, &a.owner_stake_token, amount)?;
        a.pool.pay(&a.pool.to_account_info(), &a.reward_token_program, &a.reward_vault, &a.reward_mint, &a.owner_reward_token, reward)?;
        ctx.accounts.position.close(ctx.accounts.owner.to_account_info())?;
        emit!(Unstaked { pool: ctx.accounts.pool.key(), owner: ctx.accounts.owner.key(), amount, reward });
        Ok(())
    }

    /// Adding budget needs no instruction: anyone can send reward tokens to the reward vault.
    /// This takes back only what is not promised to a staker.
    pub fn withdraw_free_budget(ctx: Context<WithdrawBudget>, amount: u64) -> Result<()> {
        let a = &ctx.accounts;
        require!(amount > 0 && amount <= free_budget(a.reward_vault.amount, &a.pool)?, StakingError::BudgetUsedUp);
        a.pool.pay(&a.pool.to_account_info(), &a.reward_token_program, &a.reward_vault, &a.reward_mint, &a.authority_reward_token, amount)
    }

    pub fn set_access(ctx: Context<Admin>, access: Access) -> Result<()> {
        ctx.accounts.pool.access = access;
        Ok(())
    }

    /// Applies to new stakes only; existing stakes keep the lock and reward they were given.
    pub fn set_offer(ctx: Context<Admin>, price: u64, terms: [Term; 3]) -> Result<()> {
        check_offer(price, &terms)?;
        ctx.accounts.pool.price = price;
        ctx.accounts.pool.terms = terms;
        Ok(())
    }

    pub fn propose_authority(ctx: Context<Admin>, new_authority: Option<Pubkey>) -> Result<()> {
        ctx.accounts.pool.pending_authority = new_authority;
        Ok(())
    }

    pub fn accept_authority(ctx: Context<AcceptAuthority>) -> Result<()> {
        let pool = &mut ctx.accounts.pool;
        require!(pool.pending_authority == Some(ctx.accounts.new_authority.key()), StakingError::NotAuthority);
        pool.authority = ctx.accounts.new_authority.key();
        pool.pending_authority = None;
        Ok(())
    }
}

pub fn reward_for(amount: u64, price: u64, bps: u16) -> Result<u64> {
    let reward = (amount as u128)
        .checked_mul(price as u128)
        .and_then(|v| v.checked_div(PRICE_UNIT))
        .and_then(|v| v.checked_mul(bps as u128))
        .ok_or(StakingError::Overflow)?
        / BPS;
    u64::try_from(reward).map_err(|_| StakingError::Overflow.into())
}

fn free_budget(vault: u64, pool: &Pool) -> Result<u64> {
    vault.checked_sub(pool.reserved_rewards).ok_or(StakingError::Overflow.into())
}

fn check_offer(price: u64, terms: &[Term; 3]) -> Result<()> {
    require!(price > 0, StakingError::BadOffer);
    for t in terms {
        require!((MIN_LOCK_SECONDS..=MAX_LOCK_SECONDS).contains(&t.seconds), StakingError::BadOffer);
        require!(t.bps > 0 && t.bps as u128 <= BPS, StakingError::BadOffer);
    }
    Ok(())
}

/// Only plain tokens: anything that could freeze, tax, redirect or seize a vault is refused.
fn check_mint(mint: &AccountInfo) -> Result<()> {
    let data = mint.try_borrow_data()?;
    let state = StateWithExtensions::<MintState>::unpack(&data)?;
    require!(state.base.freeze_authority.is_none(), StakingError::UnsupportedMint);
    for ext in state.get_extension_types()? {
        require!(
            matches!(ext, ExtensionType::MetadataPointer | ExtensionType::TokenMetadata),
            StakingError::UnsupportedMint
        );
    }
    Ok(())
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, PartialEq, Eq, Debug, InitSpace)]
pub struct Term {
    pub seconds: i64,
    /// Reward for the whole lock, in hundredths of a percent (1500 = 15%).
    pub bps: u16,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, PartialEq, Eq, Debug, InitSpace)]
pub enum Access {
    Closed,
    OwnerOnly,
    Open,
}

#[account]
#[derive(InitSpace)]
pub struct Pool {
    pub authority: Pubkey,
    /// Fixed at creation; part of the pool address.
    pub creator: Pubkey,
    pub stake_mint: Pubkey,
    pub reward_mint: Pubkey,
    pub access: Access,
    pub price: u64,
    pub terms: [Term; 3],
    pub total_staked: u64,
    /// Rewards promised to current stakers.
    pub reserved_rewards: u64,
    pub bump: u8,
    pub pending_authority: Option<Pubkey>,
}

impl Pool {
    fn pay<'info>(
        &self,
        this: &AccountInfo<'info>,
        program: &Interface<'info, TokenInterface>,
        from: &InterfaceAccount<'info, TokenAccount>,
        mint: &InterfaceAccount<'info, Mint>,
        to: &InterfaceAccount<'info, TokenAccount>,
        amount: u64,
    ) -> Result<()> {
        let seeds: &[&[u8]] =
            &[b"pool", self.stake_mint.as_ref(), self.reward_mint.as_ref(), self.creator.as_ref(), &[self.bump]];
        token_interface::transfer_checked(
            CpiContext::new_with_signer(
                program.to_account_info(),
                TransferChecked {
                    from: from.to_account_info(),
                    mint: mint.to_account_info(),
                    to: to.to_account_info(),
                    authority: this.clone(),
                },
                &[seeds],
            ),
            amount,
            mint.decimals,
        )
    }
}

/// Counts a wallet's stakes so the website can find them all without an indexer.
#[account]
#[derive(InitSpace)]
pub struct Staker {
    pub next_id: u64,
}

#[account]
#[derive(InitSpace)]
pub struct Position {
    pub pool: Pubkey,
    pub owner: Pubkey,
    pub id: u64,
    pub amount: u64,
    pub reward: u64,
    pub staked_at: i64,
    pub unlock_at: i64,
}

#[derive(Accounts)]
pub struct InitializePool<'info> {
    #[account(mut)]
    pub authority: Signer<'info>,
    #[account(mint::token_program = stake_token_program)]
    pub stake_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mint::token_program = reward_token_program)]
    pub reward_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(init, payer = authority, space = 8 + Pool::INIT_SPACE,
        seeds = [b"pool", stake_mint.key().as_ref(), reward_mint.key().as_ref(), authority.key().as_ref()], bump)]
    pub pool: Box<Account<'info, Pool>>,
    #[account(init, payer = authority, seeds = [b"stake_vault", pool.key().as_ref()], bump,
        token::mint = stake_mint, token::authority = pool, token::token_program = stake_token_program)]
    pub stake_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(init, payer = authority, seeds = [b"reward_vault", pool.key().as_ref()], bump,
        token::mint = reward_mint, token::authority = pool, token::token_program = reward_token_program)]
    pub reward_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    pub stake_token_program: Interface<'info, TokenInterface>,
    pub reward_token_program: Interface<'info, TokenInterface>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct Stake<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(mut, has_one = stake_mint)]
    pub pool: Box<Account<'info, Pool>>,
    pub stake_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut, seeds = [b"stake_vault", pool.key().as_ref()], bump)]
    pub stake_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(seeds = [b"reward_vault", pool.key().as_ref()], bump)]
    pub reward_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, token::mint = stake_mint, token::authority = owner, token::token_program = stake_token_program)]
    pub owner_stake_token: Box<InterfaceAccount<'info, TokenAccount>>,
    // Safe to reuse: it only holds a counter, is bound to pool + owner, and is never closed.
    #[account(init_if_needed, payer = owner, space = 8 + Staker::INIT_SPACE,
        seeds = [b"staker", pool.key().as_ref(), owner.key().as_ref()], bump)]
    pub staker: Box<Account<'info, Staker>>,
    #[account(init, payer = owner, space = 8 + Position::INIT_SPACE,
        seeds = [b"position", pool.key().as_ref(), owner.key().as_ref(), &staker.next_id.to_le_bytes()], bump)]
    pub position: Box<Account<'info, Position>>,
    pub stake_token_program: Interface<'info, TokenInterface>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct Unstake<'info> {
    /// Pays the network fee; gets nothing.
    pub caller: Signer<'info>,
    /// CHECK: the staker recorded in the position (`has_one` below). Only ever receives.
    #[account(mut)]
    pub owner: UncheckedAccount<'info>,
    #[account(mut, has_one = stake_mint, has_one = reward_mint)]
    pub pool: Box<Account<'info, Pool>>,
    #[account(mut, has_one = pool, has_one = owner)]
    pub position: Box<Account<'info, Position>>,
    pub stake_mint: Box<InterfaceAccount<'info, Mint>>,
    pub reward_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut, seeds = [b"stake_vault", pool.key().as_ref()], bump)]
    pub stake_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [b"reward_vault", pool.key().as_ref()], bump)]
    pub reward_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, associated_token::mint = stake_mint, associated_token::authority = owner, associated_token::token_program = stake_token_program)]
    pub owner_stake_token: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, associated_token::mint = reward_mint, associated_token::authority = owner, associated_token::token_program = reward_token_program)]
    pub owner_reward_token: Box<InterfaceAccount<'info, TokenAccount>>,
    pub stake_token_program: Interface<'info, TokenInterface>,
    pub reward_token_program: Interface<'info, TokenInterface>,
}

#[derive(Accounts)]
pub struct WithdrawBudget<'info> {
    pub authority: Signer<'info>,
    #[account(has_one = authority @ StakingError::NotAuthority, has_one = reward_mint)]
    pub pool: Box<Account<'info, Pool>>,
    pub reward_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut, seeds = [b"reward_vault", pool.key().as_ref()], bump)]
    pub reward_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, token::mint = reward_mint, token::authority = authority, token::token_program = reward_token_program)]
    pub authority_reward_token: Box<InterfaceAccount<'info, TokenAccount>>,
    pub reward_token_program: Interface<'info, TokenInterface>,
}

#[derive(Accounts)]
pub struct Admin<'info> {
    pub authority: Signer<'info>,
    #[account(mut, has_one = authority @ StakingError::NotAuthority)]
    pub pool: Box<Account<'info, Pool>>,
}

#[derive(Accounts)]
pub struct AcceptAuthority<'info> {
    pub new_authority: Signer<'info>,
    #[account(mut)]
    pub pool: Box<Account<'info, Pool>>,
}

#[event]
pub struct Staked {
    pub pool: Pubkey,
    pub owner: Pubkey,
    pub id: u64,
    pub amount: u64,
    pub reward: u64,
    pub unlock_at: i64,
}

#[event]
pub struct Unstaked {
    pub pool: Pubkey,
    pub owner: Pubkey,
    pub amount: u64,
    pub reward: u64,
}

#[error_code]
pub enum StakingError {
    #[msg("Only the pool authority can do this")]
    NotAuthority,
    #[msg("This pool is closed for new stakes")]
    Closed,
    #[msg("This pool is in test mode: only its owner can stake")]
    OwnerOnly,
    #[msg("This stake is still locked")]
    StillLocked,
    #[msg("The amount is too small")]
    AmountTooSmall,
    #[msg("The offer changed. Refresh and check the terms again")]
    OfferChanged,
    #[msg("The reward budget cannot cover this")]
    BudgetUsedUp,
    #[msg("Invalid rate, price or lock time")]
    BadOffer,
    #[msg("This token has features that are not safe for staking")]
    UnsupportedMint,
    #[msg("The vault did not receive the expected amount")]
    UnexpectedTransfer,
    #[msg("Number overflow")]
    Overflow,
}
