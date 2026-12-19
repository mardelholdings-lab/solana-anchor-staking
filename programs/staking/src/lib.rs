//! # Staking Vault — Solana / Anchor port of the EVM `StakingVault`
//!
//! A Synthetix-style staking vault: users stake an SPL token and earn a
//! second (or the same) token pro-rata by share of the pool and time staked.
//! Rewards are funded by the authority for a fixed duration at a fixed rate.
//!
//! This is a 1:1 conceptual port of `StakingVault.sol` from
//! `mardelholdings-lab/solidity-contract-pack-02`:
//!
//! | EVM (Solidity)                     | Solana (Anchor)                              |
//! |------------------------------------|----------------------------------------------|
//! | Contract storage                   | `Vault` PDA account                          |
//! | `balanceOf[user]` mapping          | `UserStake` PDA per (vault, user)            |
//! | Tokens held by the contract        | Vault-owned SPL token accounts (PDA auth)    |
//! | `updateReward` modifier            | `update_rewards()` called in each ix         |
//! | `block.timestamp`                  | `Clock::get()?.unix_timestamp`               |
//! | `transferFrom` / `transfer`        | SPL Token CPIs via `anchor_spl::token`       |
//! | `msg.sender == owner`              | `authority` signer + `has_one` constraints   |
//!
//! All reward math is checked `u128` math mirroring the Solidity
//! accumulator: `reward_per_token += elapsed * rate * 1e18 / total_staked`.

use anchor_lang::prelude::*;
use anchor_spl::token::{self, Mint, Token, TokenAccount, Transfer};

declare_id!("BWgg3Rm5XqDg7YGTTTHaV55btrC6aEJSMBaSsA8hZg8j");

/// Precision of the reward-per-token accumulator (mirrors the EVM `1e18`).
pub const REWARD_PRECISION: u128 = 1_000_000_000_000_000_000;
/// Default reward period: 7 days, same as the EVM vault.
pub const DEFAULT_REWARDS_DURATION: u64 = 7 * 24 * 60 * 60;

#[program]
pub mod staking {
    use super::*;

    /// Create the vault, its stake/reward token accounts, and store config.
    /// `staking_mint` and `reward_mint` may be the same mint.
    pub fn initialize(
        ctx: Context<Initialize>,
        rewards_duration: u64,
    ) -> Result<()> {
        require!(rewards_duration > 0, StakingError::DurationZero);

        let vault = &mut ctx.accounts.vault;
        vault.authority = ctx.accounts.authority.key();
        vault.staking_mint = ctx.accounts.staking_mint.key();
        vault.reward_mint = ctx.accounts.reward_mint.key();
        vault.stake_token_account = ctx.accounts.stake_token_account.key();
        vault.reward_token_account = ctx.accounts.reward_token_account.key();
        vault.rewards_duration = rewards_duration;
        vault.period_finish = 0;
        vault.reward_rate = 0;
        vault.last_update_time = 0;
        vault.reward_per_token_stored = 0;
        vault.total_staked = 0;
        vault.bump = ctx.bumps.vault;

        emit!(VaultInitialized {
            authority: vault.authority,
            staking_mint: vault.staking_mint,
            reward_mint: vault.reward_mint,
            rewards_duration,
        });
        Ok(())
    }

    /// Authority funds a new reward period. Mirrors EVM `notifyRewardAmount`:
    /// pulls reward tokens in, then sets `reward_rate = amount / duration`.
    pub fn fund_rewards(ctx: Context<FundRewards>, amount: u64) -> Result<()> {
        let now = now_unix()?;
        require!(amount > 0, StakingError::ZeroAmount);

        let duration: u64;
        {
            let vault = &mut ctx.accounts.vault;
            require!(
                now >= vault.period_finish,
                StakingError::PreviousPeriodActive
            );
            duration = vault.rewards_duration;
            // Settle the accumulator before changing the rate
            // (the EVM updateReward(address(0)) settle).
            update_rewards(vault, None, now)?;
        }

        token::transfer(ctx.accounts.into_transfer_context(), amount)?;

        let rate = (amount as u128)
            .checked_div(duration as u128)
            .ok_or(StakingError::MathOverflow)?;
        require!(rate > 0, StakingError::RewardRateZero);

        let vault = &mut ctx.accounts.vault;
        // Rate is paid out in whole token units per second; u64 is ample.
        vault.reward_rate = rate as u64;
        vault.last_update_time = now;
        vault.period_finish = now
            .checked_add(duration)
            .ok_or(StakingError::MathOverflow)?;

        emit!(RewardsFunded {
            amount,
            duration,
            reward_rate: vault.reward_rate,
        });
        Ok(())
    }

    /// Authority changes the reward period length between periods.
    /// Mirrors EVM `setRewardsDuration`.
    pub fn set_rewards_duration(
        ctx: Context<AuthorityOnly>,
        duration: u64,
    ) -> Result<()> {
        let now = now_unix()?;
        let vault = &mut ctx.accounts.vault;
        require!(duration > 0, StakingError::DurationZero);
        require!(
            now > vault.period_finish,
            StakingError::PeriodStillActive
        );
        vault.rewards_duration = duration;
        emit!(RewardsDurationSet { duration });
        Ok(())
    }

    /// Stake `amount` of the staking token. Mirrors EVM `stake`.
    pub fn stake(ctx: Context<Stake>, amount: u64) -> Result<()> {
        require!(amount > 0, StakingError::ZeroAmount);
        let now = now_unix()?;

        {
            let vault = &mut ctx.accounts.vault;
            let user_stake = &mut ctx.accounts.user_stake;
            // init_if_needed: only write identity fields on first use,
            // never re-initialize an existing position.
            if user_stake.user == Pubkey::default() {
                user_stake.user = ctx.accounts.user.key();
                user_stake.vault = vault.key();
                user_stake.bump = ctx.bumps.user_stake;
            }
            update_rewards(vault, Some(user_stake), now)?;
            vault.total_staked = vault
                .total_staked
                .checked_add(amount)
                .ok_or(StakingError::MathOverflow)?;
            user_stake.amount = user_stake
                .amount
                .checked_add(amount)
                .ok_or(StakingError::MathOverflow)?;
        }

        token::transfer(ctx.accounts.into_transfer_context(), amount)?;

        emit!(Staked {
            user: ctx.accounts.user.key(),
            amount,
        });
        Ok(())
    }

    /// Withdraw `amount` of stake. Mirrors EVM `withdraw`. Accrued rewards
    /// stay pending until `claim_rewards` (same as the EVM vault).
    pub fn withdraw(ctx: Context<Withdraw>, amount: u64) -> Result<()> {
        require!(amount > 0, StakingError::ZeroAmount);
        let now = now_unix()?;
        let bump = ctx.accounts.vault.bump;
        let staking_mint = ctx.accounts.vault.staking_mint;

        {
            let vault = &mut ctx.accounts.vault;
            let user_stake = &mut ctx.accounts.user_stake;
            require!(
                user_stake.amount >= amount,
                StakingError::InsufficientStake
            );
            update_rewards(vault, Some(user_stake), now)?;
            vault.total_staked = vault
                .total_staked
                .checked_sub(amount)
                .ok_or(StakingError::MathOverflow)?;
            user_stake.amount -= amount;
        }

        let seeds: &[&[u8]] = &[
            b"vault",
            staking_mint.as_ref(),
            &[bump],
        ];
        token::transfer(
            ctx.accounts
                .into_transfer_context()
                .with_signer(&[seeds]),
            amount,
        )?;

        emit!(Withdrawn {
            user: ctx.accounts.user.key(),
            amount,
        });
        Ok(())
    }

    /// Claim all accrued rewards. Mirrors EVM `getReward`.
    pub fn claim_rewards(ctx: Context<ClaimRewards>) -> Result<()> {
        let now = now_unix()?;
        let bump = ctx.accounts.vault.bump;
        let staking_mint = ctx.accounts.vault.staking_mint;

        let reward: u64;
        {
            let vault = &mut ctx.accounts.vault;
            let user_stake = &mut ctx.accounts.user_stake;
            update_rewards(vault, Some(user_stake), now)?;
            require!(
                user_stake.pending_rewards > 0,
                StakingError::NoRewards
            );
            reward = user_stake.pending_rewards as u64;
            user_stake.pending_rewards = 0;
        }

        let seeds: &[&[u8]] = &[
            b"vault",
            staking_mint.as_ref(),
            &[bump],
        ];
        token::transfer(
            ctx.accounts
                .into_transfer_context()
                .with_signer(&[seeds]),
            reward,
        )?;

        emit!(RewardPaid {
            user: ctx.accounts.user.key(),
            reward,
        });
        Ok(())
    }

    /// Withdraw the full stake and claim rewards in one instruction —
    /// the convenience combo, mirroring EVM `exit`.
    pub fn exit(ctx: Context<Exit>) -> Result<()> {
        let now = now_unix()?;
        let bump = ctx.accounts.vault.bump;
        let staking_mint = ctx.accounts.vault.staking_mint;

        let (stake_amount, reward): (u64, u64);
        {
            let vault = &mut ctx.accounts.vault;
            let user_stake = &mut ctx.accounts.user_stake;
            require!(
                user_stake.amount > 0 || user_stake.pending_rewards > 0,
                StakingError::NothingToExit
            );
            update_rewards(vault, Some(user_stake), now)?;
            stake_amount = user_stake.amount;
            reward = user_stake.pending_rewards as u64;
            vault.total_staked = vault
                .total_staked
                .checked_sub(stake_amount)
                .ok_or(StakingError::MathOverflow)?;
            user_stake.amount = 0;
            user_stake.pending_rewards = 0;
        }

        let seeds: &[&[u8]] = &[
            b"vault",
            staking_mint.as_ref(),
            &[bump],
        ];
        if stake_amount > 0 {
            token::transfer(
                ctx.accounts
                    .to_stake_transfer_context()
                    .with_signer(&[seeds]),
                stake_amount,
            )?;
            emit!(Withdrawn {
                user: ctx.accounts.user.key(),
                amount: stake_amount,
            });
        }
        if reward > 0 {
            token::transfer(
                ctx.accounts
                    .to_reward_transfer_context()
                    .with_signer(&[seeds]),
                reward,
            )?;
            emit!(RewardPaid {
                user: ctx.accounts.user.key(),
                reward,
            });
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Reward accounting — the Synthetix accumulator, ported 1:1 from the EVM
// vault's `updateReward` modifier / `rewardPerToken()` / `earned()` views.
// ---------------------------------------------------------------------------

/// Current unix time (seconds), clamped at 0.
fn now_unix() -> Result<u64> {
    let ts = Clock::get()?.unix_timestamp;
    Ok(if ts < 0 { 0 } else { ts as u64 })
}

/// `lastTimeRewardApplicable()` in the EVM vault.
fn last_time_reward_applicable(vault: &Vault, now: u64) -> u64 {
    now.min(vault.period_finish)
}

/// `rewardPerToken()` in the EVM vault, at `now`.
fn reward_per_token(vault: &Vault, now: u64) -> Result<u128> {
    if vault.total_staked == 0 {
        return Ok(vault.reward_per_token_stored);
    }
    let elapsed = last_time_reward_applicable(vault, now)
        .checked_sub(vault.last_update_time)
        .ok_or(StakingError::MathOverflow)? as u128;
    let accrued = elapsed
        .checked_mul(vault.reward_rate as u128)
        .and_then(|v| v.checked_mul(REWARD_PRECISION))
        .ok_or(StakingError::MathOverflow)?;
    let per_token = accrued
        .checked_div(vault.total_staked as u128)
        .ok_or(StakingError::MathOverflow)?;
    vault
        .reward_per_token_stored
        .checked_add(per_token)
        .ok_or(StakingError::MathOverflow.into())
}

/// Settle the vault accumulator and, when a user is given, settle that
/// user's pending rewards — the body of the EVM `updateReward` modifier.
fn update_rewards(
    vault: &mut Vault,
    user_stake: Option<&mut UserStake>,
    now: u64,
) -> Result<()> {
    vault.reward_per_token_stored = reward_per_token(vault, now)?;
    vault.last_update_time = last_time_reward_applicable(vault, now);
    if let Some(user_stake) = user_stake {
        let rpt = vault.reward_per_token_stored;
        let delta = rpt
            .checked_sub(user_stake.reward_per_token_paid)
            .ok_or(StakingError::MathOverflow)?;
        let earned = (user_stake.amount as u128)
            .checked_mul(delta)
            .ok_or(StakingError::MathOverflow)?
            .checked_div(REWARD_PRECISION)
            .ok_or(StakingError::MathOverflow)?;
        user_stake.pending_rewards = user_stake
            .pending_rewards
            .checked_add(earned)
            .ok_or(StakingError::MathOverflow)?;
        user_stake.reward_per_token_paid = rpt;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Accounts
// ---------------------------------------------------------------------------

#[account]
#[derive(InitSpace)]
pub struct Vault {
    /// Authority (the EVM `owner`): funds rewards, sets duration.
    pub authority: Pubkey,
    pub staking_mint: Pubkey,
    pub reward_mint: Pubkey,
    /// Vault-owned token account holding all stakes.
    pub stake_token_account: Pubkey,
    /// Vault-owned token account holding the reward fund.
    pub reward_token_account: Pubkey,
    pub rewards_duration: u64,
    pub period_finish: u64,
    /// Reward tokens per second, distributed pro-rata.
    pub reward_rate: u64,
    pub last_update_time: u64,
    /// Accumulator, scaled by `REWARD_PRECISION`.
    pub reward_per_token_stored: u128,
    pub total_staked: u64,
    pub bump: u8,
}

#[account]
#[derive(InitSpace)]
pub struct UserStake {
    pub user: Pubkey,
    pub vault: Pubkey,
    /// Currently staked amount (EVM `balanceOf[user]`).
    pub amount: u64,
    /// Accrued, unclaimed rewards (EVM `rewards[user]`).
    pub pending_rewards: u128,
    /// Accumulator value at last settlement (EVM `userRewardPerTokenPaid`).
    pub reward_per_token_paid: u128,
    pub bump: u8,
}

// ---------------------------------------------------------------------------
// Instruction contexts
// ---------------------------------------------------------------------------

#[derive(Accounts)]
pub struct Initialize<'info> {
    #[account(mut)]
    pub authority: Signer<'info>,

    pub staking_mint: Account<'info, Mint>,
    pub reward_mint: Account<'info, Mint>,

    #[account(
        init,
        payer = authority,
        space = 8 + Vault::INIT_SPACE,
        seeds = [b"vault", staking_mint.key().as_ref()],
        bump
    )]
    pub vault: Account<'info, Vault>,

    /// Vault's stake holding account; the vault PDA is its token authority.
    #[account(
        init,
        payer = authority,
        token::mint = staking_mint,
        token::authority = vault,
        seeds = [b"stake_vault", vault.key().as_ref()],
        bump
    )]
    pub stake_token_account: Account<'info, TokenAccount>,

    /// Vault's reward holding account; the vault PDA is its token authority.
    #[account(
        init,
        payer = authority,
        token::mint = reward_mint,
        token::authority = vault,
        seeds = [b"reward_vault", vault.key().as_ref()],
        bump
    )]
    pub reward_token_account: Account<'info, TokenAccount>,

    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
    pub rent: Sysvar<'info, Rent>,
}

#[derive(Accounts)]
pub struct FundRewards<'info> {
    #[account(mut)]
    pub authority: Signer<'info>,

    #[account(
        mut,
        has_one = authority,
        has_one = reward_token_account,
        seeds = [b"vault", vault.staking_mint.as_ref()],
        bump = vault.bump
    )]
    pub vault: Account<'info, Vault>,

    #[account(
        mut,
        token::mint = vault.reward_mint,
        token::authority = authority
    )]
    pub authority_reward_account: Account<'info, TokenAccount>,

    #[account(mut)]
    pub reward_token_account: Account<'info, TokenAccount>,

    pub token_program: Program<'info, Token>,
}

impl<'info> FundRewards<'info> {
    fn into_transfer_context(&self) -> CpiContext<'_, '_, '_, 'info, Transfer<'info>> {
        CpiContext::new(
            self.token_program.to_account_info(),
            Transfer {
                from: self.authority_reward_account.to_account_info(),
                to: self.reward_token_account.to_account_info(),
                authority: self.authority.to_account_info(),
            },
        )
    }
}

#[derive(Accounts)]
pub struct AuthorityOnly<'info> {
    pub authority: Signer<'info>,

    #[account(
        mut,
        has_one = authority,
        seeds = [b"vault", vault.staking_mint.as_ref()],
        bump = vault.bump
    )]
    pub vault: Account<'info, Vault>,
}

#[derive(Accounts)]
pub struct Stake<'info> {
    #[account(mut)]
    pub user: Signer<'info>,

    #[account(
        mut,
        has_one = stake_token_account,
        seeds = [b"vault", vault.staking_mint.as_ref()],
        bump = vault.bump
    )]
    pub vault: Account<'info, Vault>,

    #[account(
        init_if_needed,
        payer = user,
        space = 8 + UserStake::INIT_SPACE,
        seeds = [b"user_stake", vault.key().as_ref(), user.key().as_ref()],
        bump
    )]
    pub user_stake: Account<'info, UserStake>,

    #[account(
        mut,
        token::mint = vault.staking_mint,
        token::authority = user
    )]
    pub user_token_account: Account<'info, TokenAccount>,

    #[account(mut)]
    pub stake_token_account: Account<'info, TokenAccount>,

    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

impl<'info> Stake<'info> {
    fn into_transfer_context(&self) -> CpiContext<'_, '_, '_, 'info, Transfer<'info>> {
        CpiContext::new(
            self.token_program.to_account_info(),
            Transfer {
                from: self.user_token_account.to_account_info(),
                to: self.stake_token_account.to_account_info(),
                authority: self.user.to_account_info(),
            },
        )
    }
}

#[derive(Accounts)]
pub struct Withdraw<'info> {
    #[account(mut)]
    pub user: Signer<'info>,

    #[account(
        mut,
        has_one = stake_token_account,
        seeds = [b"vault", vault.staking_mint.as_ref()],
        bump = vault.bump
    )]
    pub vault: Account<'info, Vault>,

    #[account(
        mut,
        has_one = user,
        has_one = vault,
        seeds = [b"user_stake", vault.key().as_ref(), user.key().as_ref()],
        bump = user_stake.bump
    )]
    pub user_stake: Account<'info, UserStake>,

    #[account(
        mut,
        token::mint = vault.staking_mint,
        token::authority = user
    )]
    pub user_token_account: Account<'info, TokenAccount>,

    #[account(mut)]
    pub stake_token_account: Account<'info, TokenAccount>,

    pub token_program: Program<'info, Token>,
}

impl<'info> Withdraw<'info> {
    fn into_transfer_context(&self) -> CpiContext<'_, '_, '_, 'info, Transfer<'info>> {
        CpiContext::new(
            self.token_program.to_account_info(),
            Transfer {
                from: self.stake_token_account.to_account_info(),
                to: self.user_token_account.to_account_info(),
                authority: self.vault.to_account_info(),
            },
        )
    }
}

#[derive(Accounts)]
pub struct ClaimRewards<'info> {
    #[account(mut)]
    pub user: Signer<'info>,

    #[account(
        mut,
        has_one = reward_token_account,
        seeds = [b"vault", vault.staking_mint.as_ref()],
        bump = vault.bump
    )]
    pub vault: Account<'info, Vault>,

    #[account(
        mut,
        has_one = user,
        has_one = vault,
        seeds = [b"user_stake", vault.key().as_ref(), user.key().as_ref()],
        bump = user_stake.bump
    )]
    pub user_stake: Account<'info, UserStake>,

    /// The user's reward-token account (may equal their stake account when
    /// staking and reward mints are the same).
    #[account(
        mut,
        token::mint = vault.reward_mint,
        token::authority = user
    )]
    pub user_reward_account: Account<'info, TokenAccount>,

    #[account(mut)]
    pub reward_token_account: Account<'info, TokenAccount>,

    pub token_program: Program<'info, Token>,
}

impl<'info> ClaimRewards<'info> {
    fn into_transfer_context(&self) -> CpiContext<'_, '_, '_, 'info, Transfer<'info>> {
        CpiContext::new(
            self.token_program.to_account_info(),
            Transfer {
                from: self.reward_token_account.to_account_info(),
                to: self.user_reward_account.to_account_info(),
                authority: self.vault.to_account_info(),
            },
        )
    }
}

#[derive(Accounts)]
pub struct Exit<'info> {
    #[account(mut)]
    pub user: Signer<'info>,

    #[account(
        mut,
        has_one = stake_token_account,
        has_one = reward_token_account,
        seeds = [b"vault", vault.staking_mint.as_ref()],
        bump = vault.bump
    )]
    pub vault: Account<'info, Vault>,

    #[account(
        mut,
        has_one = user,
        has_one = vault,
        seeds = [b"user_stake", vault.key().as_ref(), user.key().as_ref()],
        bump = user_stake.bump
    )]
    pub user_stake: Account<'info, UserStake>,

    #[account(
        mut,
        token::mint = vault.staking_mint,
        token::authority = user
    )]
    pub user_token_account: Account<'info, TokenAccount>,

    #[account(
        mut,
        token::mint = vault.reward_mint,
        token::authority = user
    )]
    pub user_reward_account: Account<'info, TokenAccount>,

    #[account(mut)]
    pub stake_token_account: Account<'info, TokenAccount>,

    #[account(mut)]
    pub reward_token_account: Account<'info, TokenAccount>,

    pub token_program: Program<'info, Token>,
}

impl<'info> Exit<'info> {
    fn to_stake_transfer_context(&self) -> CpiContext<'_, '_, '_, 'info, Transfer<'info>> {
        CpiContext::new(
            self.token_program.to_account_info(),
            Transfer {
                from: self.stake_token_account.to_account_info(),
                to: self.user_token_account.to_account_info(),
                authority: self.vault.to_account_info(),
            },
        )
    }

    fn to_reward_transfer_context(&self) -> CpiContext<'_, '_, '_, 'info, Transfer<'info>> {
        CpiContext::new(
            self.token_program.to_account_info(),
            Transfer {
                from: self.reward_token_account.to_account_info(),
                to: self.user_reward_account.to_account_info(),
                authority: self.vault.to_account_info(),
            },
        )
    }
}

// ---------------------------------------------------------------------------
// Events & errors
// ---------------------------------------------------------------------------

#[event]
pub struct VaultInitialized {
    pub authority: Pubkey,
    pub staking_mint: Pubkey,
    pub reward_mint: Pubkey,
    pub rewards_duration: u64,
}

#[event]
pub struct Staked {
    pub user: Pubkey,
    pub amount: u64,
}

#[event]
pub struct Withdrawn {
    pub user: Pubkey,
    pub amount: u64,
}

#[event]
pub struct RewardPaid {
    pub user: Pubkey,
    pub reward: u64,
}

#[event]
pub struct RewardsFunded {
    pub amount: u64,
    pub duration: u64,
    pub reward_rate: u64,
}

#[event]
pub struct RewardsDurationSet {
    pub duration: u64,
}

#[error_code]
pub enum StakingError {
    #[msg("Amount is zero")]
    ZeroAmount,
    #[msg("Insufficient staked balance")]
    InsufficientStake,
    #[msg("No rewards to claim")]
    NoRewards,
    #[msg("Nothing to exit with")]
    NothingToExit,
    #[msg("Reward period still active")]
    PeriodStillActive,
    #[msg("Previous reward period still active")]
    PreviousPeriodActive,
    #[msg("Reward rate is zero (fund more or shorten the duration)")]
    RewardRateZero,
    #[msg("Rewards duration is zero")]
    DurationZero,
    #[msg("Math overflow")]
    MathOverflow,
}
