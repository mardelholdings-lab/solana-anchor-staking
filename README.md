# Solana Anchor Staking Vault

A Synthetix-style staking vault on **Solana**, written in **Rust** with the
**Anchor** framework — a 1:1 conceptual port of the EVM `StakingVault` from
[solidity-contract-pack-02](https://github.com/mardelholdings-lab/solidity-contract-pack-02)
(Build #10 of the Mardel Holdings Top-10 portfolio slate).

Users stake an SPL token and earn a second (or the same) token, pro-rata by
share of the pool and time staked. The authority funds reward periods at a
fixed rate; a reward-per-token accumulator distributes them — the same
accounting algorithm as the Solidity original, translated to Solana's
account model.

## Architecture

```
programs/staking/src/lib.rs   — the whole program (single file, like the .sol)
tests/staking.ts              — Anchor TS test suite
Anchor.toml / Cargo.toml      — workspace config
```

### Accounts

| Account | PDA seeds | Role |
|---|---|---|
| `Vault` | `["vault", staking_mint]` | Global state: authority, mints, reward rate/period, accumulator, `total_staked` (the EVM contract's storage) |
| `UserStake` | `["user_stake", vault, user]` | Per-user position: staked amount, pending rewards, accumulator checkpoint (the EVM `balanceOf` / `rewards` / `userRewardPerTokenPaid` mappings) |
| Stake token account | `["stake_vault", vault]` | SPL token account, owned by the Vault PDA, holding all stakes |
| Reward token account | `["reward_vault", vault]` | SPL token account, owned by the Vault PDA, holding the reward fund |

### Instructions

| Anchor instruction | EVM equivalent | Notes |
|---|---|---|
| `initialize` | constructor | Creates vault + both token accounts; sets `rewards_duration` |
| `fund_rewards` | `notifyRewardAmount` | Authority-only (`has_one = authority`); pulls reward tokens in, sets `reward_rate = amount / duration`, opens the period |
| `set_rewards_duration` | `setRewardsDuration` | Authority-only; only between periods |
| `stake` | `stake` | Creates the `UserStake` PDA on first use (`init_if_needed`) |
| `withdraw` | `withdraw` | Rewards stay pending; stake returns from the vault PDA via signed CPI |
| `claim_rewards` | `getReward` | Pays out all accrued rewards; reverts when zero |
| `exit` | `exit` | Full withdraw + claim in one instruction |

### How it maps to the EVM version

- **Reward math is identical.** `reward_per_token_stored` accumulates
  `elapsed * reward_rate * 1e18 / total_staked` in checked `u128` math —
  the same formula, the same 1e18 precision, the same
  settle-on-every-interaction discipline as the Solidity `updateReward`
  modifier (here an internal `update_rewards()` called at the top of
  `stake` / `withdraw` / `claim_rewards` / `exit` / `fund_rewards`).
- **`block.timestamp` → `Clock` sysvar** (`unix_timestamp`, seconds).
- **`transferFrom` / `transfer` → SPL Token CPIs** via `anchor_spl::token`.
  Payouts from the vault are signed by the Vault PDA (`with_signer` with the
  vault seeds) — Solana's equivalent of "the contract sends its own tokens".
- **`onlyOwner` → signer + `has_one` constraints.** The authority is an
  Anchor `Signer` whose key must match `vault.authority`; users can only
  ever touch their own `UserStake` PDA because the PDA is derived from the
  signer's key.
- **Same-mint support:** staking and reward mints may be identical, as in
  the EVM vault.

### Security posture

- All arithmetic is `checked_*` with a `MathOverflow` error — no silent
  wrapping (workspace release profile also sets `overflow-checks = true`).
- Token accounts are constrained by mint and authority on every
  instruction; vault accounts are re-derived from seeds + stored bump on
  every call.
- Users cannot over-withdraw (`InsufficientStake`), cannot claim with no
  rewards (`NoRewards`), and cannot fund or reconfigure the vault (only the
  authority signer can).

## Build & test

```bash
anchor build
anchor test        # spins up a local validator, deploys, runs tests/staking.ts
# or, once built:
yarn install && yarn run ts-mocha -p ./tsconfig.json -t 1000000 tests/**/*.ts
```

Program ID (localnet): `BWgg3Rm5XqDg7YGTTTHaV55btrC6aEJSMBaSsA8hZg8j`

## Verification status — read this before trusting the code

See [TEST-REPORT.md](./TEST-REPORT.md) for exactly what was run in this
environment, with dates and outputs. Summary at publication time
(Dec 19, 2026):

- Toolchain installed for this build: Rust 1.100.1 (rustup), Solana CLI
  4.4.2 + 2.1.21 (Agave), Anchor CLI 0.31.1 (official release binary).
- ✅ `cargo check` — passes.
- ✅ `cargo-build-sbf` — passes; the program compiles for the real Solana
  target (`staking.so`, 333,960 bytes).
- ✅ `anchor build` — passes; IDL + TypeScript types generated.
- ❌ `anchor test` — **not run to completion.** The build sandbox blocks
  `io_uring` (the Agave 4.4.2 validator panics on it) and its 1.5 shared
  vCPUs starved the 2.1.21 validator before the suite could finish. The
  TS tests in `tests/staking.ts` are written and ready but have **not**
  been observed passing. Details and the exact failure modes are in
  TEST-REPORT.md — nothing is claimed there that did not actually run.

## Honest limitations

- **Template, not audited.** Do not hold real funds at scale with this
  until an independent audit, and run the authority from a multisig
  (e.g. Squads) with a timelock on admin actions.
- Single staking mint + single reward mint per vault; no fee-on-transfer
  token support (same caveat as the EVM original); rewards use whole-second
  clock granularity, as on-chain.
- Not deployed to devnet/mainnet — deployment is the owner's wallet step.

## License

MIT
