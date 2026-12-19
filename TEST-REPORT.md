# Test & Verification Report — solana-anchor-staking

**Date:** December 19, 2026
**Environment:** Linux VM, 1.5 shared vCPUs, ~6 GB RAM (this matters below)

## Toolchain — installed fresh for this build

| Tool | Version | How |
|---|---|---|
| Rust / Cargo | rustc 1.100.1, cargo 1.100.1 | rustup, minimal profile |
| Solana CLI | 4.4.2 (Agave) | Anza installer |
| Solana CLI (test validator) | 2.1.21 (Agave) | `agave-install init 2.1.21` |
| Anchor CLI | 0.31.1 | Official prebuilt binary from the coral-xyz/anchor GitHub release |
| Node / yarn | v24.22.1 / 1.22.22 | system / npm |

Notes: building `avm` from source failed on this machine (compile error
under rustc 1.100 after ~10 min), so the Anchor CLI was installed from the
official release binary instead — the same binary `avm` would have fetched.
Cargo resolved `anchor-lang`/`anchor-spl` to 0.31.3 (semver-compatible with
the `0.31.1` requirement) — see `Cargo.lock`.

## What WAS verified ✅

1. **`cargo check -p staking` — PASS.** Full host-target type/borrow check
   of the program against Anchor 0.31. Two real bugs were caught and fixed
   during this step: the `init-if-needed` cargo feature had to be enabled
   for `init_if_needed`, and `fund_rewards` held a mutable borrow of the
   vault across the token CPI (restructured to settle → transfer → update,
   the same order the EVM vault uses).
2. **`cargo-build-sbf` — PASS (the real target compile).** The program
   compiled for the Solana SBF/BPF target in release mode:
   `target/deploy/staking.so`, 333,960 bytes.
3. **`anchor build` — PASS.** IDL generated (`target/idl/staking.json`)
   and TypeScript types generated (`target/types/staking.ts`) — this also
   proves the IDL-extraction build of the program compiles.
   (First attempt failed for an environment reason: this VM's `/tmp` is a
   512 MB tmpfs that the failed `avm` build had filled; fixed by cleaning
   it and pointing `TMPDIR` at the home disk.)

## What was NOT verified ❌ — read this plainly

**The TypeScript test suite (`tests/staking.ts`, run via `anchor test`)
was NOT run to completion in this environment. No test in it has been
observed passing.** The suite is written and ready; the blocker is this
sandbox, in three specific, documented ways:

1. The Agave **4.4.2 test validator panics here**: the sandbox blocks
   `io_uring` (`io_uring NOT supported: Operation not permitted`), and
   4.4.2 asserts on it (`assertion failed: io_uring_supported()`).
   → Switched to the **2.1.21 validator**, which boots fine.
2. Anchor's default 5 s validator startup wait was far too short for this
   throttled CPU → raised to 120 s via `[test] startup_wait` in
   `Anchor.toml` (kept in the repo; harmless on a normal machine).
3. With 2.1.21, the validator booted, the program deployed, and mocha
   began executing — then the run hit sandbox performance limits:
   the faucet rejected setup airdrops (fixed in the test: users are now
   funded by wallet transfer), the first transaction exceeded web3.js's
   30 s confirmation timeout (fixed in the test: single batched funding
   transaction with retries), and the final full-suite attempt was
   terminated by the runtime after ~30 minutes without finishing —
   the validator on 1.5 shared vCPUs is simply too slow here.

**On a normal development machine, `anchor build && anchor test` is the
expected path and the suite is written to pass there** — but that is an
expectation, not a result. Treat the on-chain behavior as
compile-verified and code-reviewed, **not** test-verified, until the suite
has been run green somewhere.

## Also not done

- No devnet/mainnet deployment. The program keypair lives in
  `target/deploy/staking-keypair.json` (gitignored, never committed).
- No audit. See README "Honest limitations".
