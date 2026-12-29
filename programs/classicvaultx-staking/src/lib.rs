//! CLASSICVAULTX staking: lock a token for 90 days, earn that token and SOL from a funded reward budget.
//!
//! What the pool authority can do: fund rewards, pause NEW stakes, hand over the role.
//! What nobody can do: withdraw someone else's stake, shorten or extend a lock, take rewards back out.
//! NOT AUDITED. Do not use with real money before an independent review.
use anchor_lang::prelude::*;
use anchor_lang::system_program;
use anchor_spl::token_2022::spl_token_2022::{
    extension::{BaseStateWithExtensions, ExtensionType, StateWithExtensions},
    state::Mint as MintState,
};
use anchor_spl::token_interface::{self, Mint, TokenAccount, TokenInterface, TransferChecked};

pub mod math;
use math::RewardStream;

declare_id!("CBio5MrD6BQ3ywsmsitracFkscYLkAt7EWh9oG1DmgaG");

pub const LOCK_SECONDS: i64 = 90 * 86_400;
pub const MIN_REWARD_SECONDS: i64 = 86_400;
pub const MAX_REWARD_SECONDS: i64 = 2 * 365 * 86_400;

#[program]
pub mod classicvaultx_staking {
    use super::*;

    /// The pool address depends on the authority, so nobody can create "your" pool before you.
    pub fn initialize_pool(ctx: Context<InitializePool>) -> Result<()> {
        check_mint(&ctx.accounts.stake_mint.to_account_info())?;

        let rent = Rent::get()?.minimum_balance(0);
        let missing = rent.saturating_sub(ctx.accounts.sol_vault.lamports());
        if missing > 0 {
            pay_in_sol(&ctx.accounts.system_program, &ctx.accounts.authority, &ctx.accounts.sol_vault, missing)?;
        }

        let now = Clock::get()?.unix_timestamp;
        let stream = RewardStream { last_update: now, ..Default::default() };
        ctx.accounts.pool.set_inner(Pool {
            authority: ctx.accounts.authority.key(),
            creator: ctx.accounts.authority.key(),
            pending_authority: None,
            stake_mint: ctx.accounts.stake_mint.key(),
            total_staked: 0,
            paused: false,
            token_rewards: stream,
            sol_rewards: stream,
            bump: ctx.bumps.pool,
            sol_vault_bump: ctx.bumps.sol_vault,
        });
        Ok(())
    }

    pub fn stake(ctx: Context<Stake>, amount: u64) -> Result<()> {
        require!(!ctx.accounts.pool.paused, StakingError::Paused);
        require!(amount > 0, StakingError::AmountTooSmall);
        let now = Clock::get()?.unix_timestamp;
        ctx.accounts.pool.accrue(now)?;

        let before = ctx.accounts.stake_vault.amount;
        token_interface::transfer_checked(
            CpiContext::new(
                ctx.accounts.token_program.to_account_info(),
                TransferChecked {
                    from: ctx.accounts.owner_token.to_account_info(),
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
        let staker = &mut ctx.accounts.staker;
        let id = staker.next_id;
        staker.next_id = id.checked_add(1).ok_or(StakingError::Overflow)?;

        let unlock_at = now.checked_add(LOCK_SECONDS).ok_or(StakingError::Overflow)?;
        ctx.accounts.position.set_inner(Position {
            pool: pool.key(),
            owner: ctx.accounts.owner.key(),
            id,
            amount,
            unlock_at,
            token_checkpoint: pool.token_rewards.acc_per_unit,
            sol_checkpoint: pool.sol_rewards.acc_per_unit,
        });
        emit!(Staked { pool: pool.key(), owner: ctx.accounts.owner.key(), id, amount, unlock_at });
        Ok(())
    }

    /// Pays the rewards earned so far. Works during the lock and while paused.
    pub fn claim(ctx: Context<Settle>) -> Result<()> {
        ctx.accounts.pay_rewards()
    }

    /// Returns the full stake after the lock, with any rewards. Works while paused.
    pub fn unstake(ctx: Context<Settle>) -> Result<()> {
        require!(Clock::get()?.unix_timestamp >= ctx.accounts.position.unlock_at, StakingError::StillLocked);
        ctx.accounts.pay_rewards()?;
        let amount = ctx.accounts.position.amount;
        let pool = &mut ctx.accounts.pool;
        pool.total_staked = pool.total_staked.checked_sub(amount).ok_or(StakingError::Overflow)?;
        ctx.accounts.pay_tokens(ctx.accounts.stake_vault.to_account_info(), amount)?;
        ctx.accounts.position.close(ctx.accounts.owner.to_account_info())?;
        emit!(Unstaked { pool: ctx.accounts.pool.key(), owner: ctx.accounts.owner.key(), amount });
        Ok(())
    }

    pub fn fund_token_rewards(ctx: Context<FundToken>, amount: u64, duration: i64) -> Result<()> {
        check_funding(amount, duration)?;
        let now = Clock::get()?.unix_timestamp;
        ctx.accounts.pool.accrue(now)?;
        let before = ctx.accounts.reward_vault.amount;
        token_interface::transfer_checked(
            CpiContext::new(
                ctx.accounts.token_program.to_account_info(),
                TransferChecked {
                    from: ctx.accounts.authority_token.to_account_info(),
                    mint: ctx.accounts.stake_mint.to_account_info(),
                    to: ctx.accounts.reward_vault.to_account_info(),
                    authority: ctx.accounts.authority.to_account_info(),
                },
            ),
            amount,
            ctx.accounts.stake_mint.decimals,
        )?;
        ctx.accounts.reward_vault.reload()?;
        require!(ctx.accounts.reward_vault.amount.checked_sub(before) == Some(amount), StakingError::UnexpectedTransfer);
        ctx.accounts.pool.token_rewards.fund(now, amount, duration)?;
        emit!(Funded { pool: ctx.accounts.pool.key(), sol: false, amount, duration });
        Ok(())
    }

    pub fn fund_sol_rewards(ctx: Context<FundSol>, lamports: u64, duration: i64) -> Result<()> {
        check_funding(lamports, duration)?;
        let now = Clock::get()?.unix_timestamp;
        ctx.accounts.pool.accrue(now)?;
        pay_in_sol(&ctx.accounts.system_program, &ctx.accounts.authority, &ctx.accounts.sol_vault, lamports)?;
        ctx.accounts.pool.sol_rewards.fund(now, lamports, duration)?;
        emit!(Funded { pool: ctx.accounts.pool.key(), sol: true, amount: lamports, duration });
        Ok(())
    }

    /// Only blocks new stakes. Claims and withdrawals cannot be paused.
    pub fn set_paused(ctx: Context<Admin>, paused: bool) -> Result<()> {
        ctx.accounts.pool.paused = paused;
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

fn check_funding(amount: u64, duration: i64) -> Result<()> {
    require!(amount > 0, StakingError::AmountTooSmall);
    require!((MIN_REWARD_SECONDS..=MAX_REWARD_SECONDS).contains(&duration), StakingError::BadDuration);
    Ok(())
}

/// Only plain tokens: anything that could freeze, tax, redirect or seize the vault is refused.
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

fn pay_in_sol<'info>(
    system: &Program<'info, System>,
    from: &Signer<'info>,
    to: &SystemAccount<'info>,
    lamports: u64,
) -> Result<()> {
    system_program::transfer(
        CpiContext::new(
            system.to_account_info(),
            system_program::Transfer { from: from.to_account_info(), to: to.to_account_info() },
        ),
        lamports,
    )
}

#[account]
#[derive(InitSpace)]
pub struct Pool {
    pub authority: Pubkey,
    /// Fixed at creation; part of the pool address.
    pub creator: Pubkey,
    pub pending_authority: Option<Pubkey>,
    pub stake_mint: Pubkey,
    pub total_staked: u64,
    pub paused: bool,
    pub token_rewards: RewardStream,
    pub sol_rewards: RewardStream,
    pub bump: u8,
    pub sol_vault_bump: u8,
}

impl Pool {
    fn accrue(&mut self, now: i64) -> Result<()> {
        self.token_rewards.accrue(now, self.total_staked)?;
        self.sol_rewards.accrue(now, self.total_staked)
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
    pub unlock_at: i64,
    pub token_checkpoint: u128,
    pub sol_checkpoint: u128,
}

#[derive(Accounts)]
pub struct InitializePool<'info> {
    #[account(mut)]
    pub authority: Signer<'info>,
    #[account(mint::token_program = token_program)]
    pub stake_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(init, payer = authority, space = 8 + Pool::INIT_SPACE,
        seeds = [b"pool", stake_mint.key().as_ref(), authority.key().as_ref()], bump)]
    pub pool: Box<Account<'info, Pool>>,
    #[account(init, payer = authority, seeds = [b"stake_vault", pool.key().as_ref()], bump,
        token::mint = stake_mint, token::authority = pool, token::token_program = token_program)]
    pub stake_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(init, payer = authority, seeds = [b"reward_vault", pool.key().as_ref()], bump,
        token::mint = stake_mint, token::authority = pool, token::token_program = token_program)]
    pub reward_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [b"sol_vault", pool.key().as_ref()], bump)]
    pub sol_vault: SystemAccount<'info>,
    pub token_program: Interface<'info, TokenInterface>,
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
    #[account(mut, token::mint = stake_mint, token::authority = owner, token::token_program = token_program)]
    pub owner_token: Box<InterfaceAccount<'info, TokenAccount>>,
    // Safe to reuse: it only holds a counter, is bound to pool + owner, and is never closed.
    #[account(init_if_needed, payer = owner, space = 8 + Staker::INIT_SPACE,
        seeds = [b"staker", pool.key().as_ref(), owner.key().as_ref()], bump)]
    pub staker: Box<Account<'info, Staker>>,
    #[account(init, payer = owner, space = 8 + Position::INIT_SPACE,
        seeds = [b"position", pool.key().as_ref(), owner.key().as_ref(), &staker.next_id.to_le_bytes()], bump)]
    pub position: Box<Account<'info, Position>>,
    pub token_program: Interface<'info, TokenInterface>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct Settle<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(mut, has_one = stake_mint)]
    pub pool: Box<Account<'info, Pool>>,
    #[account(mut, has_one = pool, has_one = owner)]
    pub position: Box<Account<'info, Position>>,
    pub stake_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut, seeds = [b"stake_vault", pool.key().as_ref()], bump)]
    pub stake_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [b"reward_vault", pool.key().as_ref()], bump)]
    pub reward_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [b"sol_vault", pool.key().as_ref()], bump = pool.sol_vault_bump)]
    pub sol_vault: SystemAccount<'info>,
    #[account(mut, token::mint = stake_mint, token::authority = owner, token::token_program = token_program)]
    pub owner_token: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_program: Interface<'info, TokenInterface>,
    pub system_program: Program<'info, System>,
}

impl<'info> Settle<'info> {
    fn pay_rewards(&mut self) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        self.pool.accrue(now)?;
        let staked = self.position.amount;
        let tokens = self.pool.token_rewards.settle(staked, &mut self.position.token_checkpoint)?;
        let lamports = self.pool.sol_rewards.settle(staked, &mut self.position.sol_checkpoint)?;
        if tokens > 0 {
            self.pay_tokens(self.reward_vault.to_account_info(), tokens)?;
        }
        if lamports > 0 {
            let pool_key = self.pool.key();
            let seeds: &[&[u8]] = &[b"sol_vault", pool_key.as_ref(), &[self.pool.sol_vault_bump]];
            system_program::transfer(
                CpiContext::new_with_signer(
                    self.system_program.to_account_info(),
                    system_program::Transfer {
                        from: self.sol_vault.to_account_info(),
                        to: self.owner.to_account_info(),
                    },
                    &[seeds],
                ),
                lamports,
            )?;
        }
        emit!(Claimed { pool: self.pool.key(), owner: self.owner.key(), tokens, lamports });
        Ok(())
    }

    fn pay_tokens(&self, from: AccountInfo<'info>, amount: u64) -> Result<()> {
        let seeds: &[&[u8]] =
            &[b"pool", self.pool.stake_mint.as_ref(), self.pool.creator.as_ref(), &[self.pool.bump]];
        token_interface::transfer_checked(
            CpiContext::new_with_signer(
                self.token_program.to_account_info(),
                TransferChecked {
                    from,
                    mint: self.stake_mint.to_account_info(),
                    to: self.owner_token.to_account_info(),
                    authority: self.pool.to_account_info(),
                },
                &[seeds],
            ),
            amount,
            self.stake_mint.decimals,
        )
    }
}

#[derive(Accounts)]
pub struct FundToken<'info> {
    #[account(mut)]
    pub authority: Signer<'info>,
    #[account(mut, has_one = authority @ StakingError::NotAuthority, has_one = stake_mint)]
    pub pool: Box<Account<'info, Pool>>,
    pub stake_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut, seeds = [b"reward_vault", pool.key().as_ref()], bump)]
    pub reward_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, token::mint = stake_mint, token::authority = authority, token::token_program = token_program)]
    pub authority_token: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_program: Interface<'info, TokenInterface>,
}

#[derive(Accounts)]
pub struct FundSol<'info> {
    #[account(mut)]
    pub authority: Signer<'info>,
    #[account(mut, has_one = authority @ StakingError::NotAuthority)]
    pub pool: Box<Account<'info, Pool>>,
    #[account(mut, seeds = [b"sol_vault", pool.key().as_ref()], bump = pool.sol_vault_bump)]
    pub sol_vault: SystemAccount<'info>,
    pub system_program: Program<'info, System>,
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
    pub unlock_at: i64,
}

#[event]
pub struct Claimed {
    pub pool: Pubkey,
    pub owner: Pubkey,
    pub tokens: u64,
    pub lamports: u64,
}

#[event]
pub struct Unstaked {
    pub pool: Pubkey,
    pub owner: Pubkey,
    pub amount: u64,
}

#[event]
pub struct Funded {
    pub pool: Pubkey,
    pub sol: bool,
    pub amount: u64,
    pub duration: i64,
}

#[error_code]
pub enum StakingError {
    #[msg("Only the pool authority can do this")]
    NotAuthority,
    #[msg("New stakes are paused")]
    Paused,
    #[msg("This stake is still locked")]
    StillLocked,
    #[msg("The amount is too small")]
    AmountTooSmall,
    #[msg("Rewards must run for between 1 day and 2 years")]
    BadDuration,
    #[msg("This top-up would slow down rewards already running")]
    RateWouldDrop,
    #[msg("This token has features that are not safe for staking")]
    UnsupportedMint,
    #[msg("The vault did not receive the expected amount")]
    UnexpectedTransfer,
    #[msg("Reward accounting error")]
    RewardShortfall,
    #[msg("Number overflow")]
    Overflow,
}
