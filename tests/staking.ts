import * as anchor from "@coral-xyz/anchor";
import { Program } from "@coral-xyz/anchor";
import { Staking } from "../target/types/staking";
import {
  createMint,
  getOrCreateAssociatedTokenAccount,
  mintTo,
  getAccount,
} from "@solana/spl-token";
import { assert } from "chai";

/**
 * Anchor tests for the staking vault — the Solana port of the EVM
 * StakingVault (solidity-contract-pack-02).
 *
 * Reward timing note: the vault accrues rewards from the on-chain Clock,
 * and a local validator runs in real time, so reward amounts are asserted
 * against the same accumulator formula the program uses, with a small
 * tolerance for the seconds that pass between transactions. Stake and
 * withdrawal amounts are asserted exactly.
 */
describe("staking", () => {
  const provider = anchor.AnchorProvider.env();
  anchor.setProvider(provider);
  const program = anchor.workspace.Staking as Program<Staking>;
  const authority = provider.wallet as anchor.Wallet;

  const REWARDS_DURATION = new anchor.BN(100); // 100 seconds
  const FUND_AMOUNT = 100_000; // reward tokens -> rate = 1000 / second
  const EXPECTED_RATE = FUND_AMOUNT / REWARDS_DURATION.toNumber();

  let stakeMint: anchor.web3.PublicKey;
  let rewardMint: anchor.web3.PublicKey;
  let vaultPda: anchor.web3.PublicKey;
  let stakeVaultAcct: anchor.web3.PublicKey;
  let rewardVaultAcct: anchor.web3.PublicKey;
  let authorityStakeAta: anchor.web3.PublicKey;
  let authorityRewardAta: anchor.web3.PublicKey;

  const alice = anchor.web3.Keypair.generate();
  const bob = anchor.web3.Keypair.generate();
  const carol = anchor.web3.Keypair.generate(); // never stakes

  let aliceStakeAta: anchor.web3.PublicKey;
  let aliceRewardAta: anchor.web3.PublicKey;
  let bobStakeAta: anchor.web3.PublicKey;
  let bobRewardAta: anchor.web3.PublicKey;
  let carolRewardAta: anchor.web3.PublicKey;

  const userStakePda = (user: anchor.web3.PublicKey) =>
    anchor.web3.PublicKey.findProgramAddressSync(
      [Buffer.from("user_stake"), vaultPda.toBuffer(), user.toBuffer()],
      program.programId
    )[0];

  const balance = async (ata: anchor.web3.PublicKey) =>
    Number((await getAccount(provider.connection, ata)).amount);

  const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

  before(async () => {
    // Fund the test users with SOL for fees/rent, transferred from the
    // provider wallet (the local validator's faucet rejects airdrops
    // above its per-request cap, so don't rely on requestAirdrop).
    // One transaction for all three, retried: on a slow/shared-CPU host
    // the freshly-booted validator can take >30s to confirm the first
    // transaction, which trips web3.js's default confirmation timeout.
    const fundTx = () => {
      const tx = new anchor.web3.Transaction();
      for (const kp of [alice, bob, carol]) {
        tx.add(
          anchor.web3.SystemProgram.transfer({
            fromPubkey: authority.publicKey,
            toPubkey: kp.publicKey,
            lamports: 2 * anchor.web3.LAMPORTS_PER_SOL,
          })
        );
      }
      return tx;
    };
    let funded = false;
    for (let attempt = 0; attempt < 8 && !funded; attempt++) {
      try {
        await provider.sendAndConfirm(fundTx());
        funded = true;
      } catch (e) {
        // Check whether a previous attempt actually landed before retrying.
        const bal = await provider.connection.getBalance(alice.publicKey);
        if (bal >= 2 * anchor.web3.LAMPORTS_PER_SOL) {
          funded = true;
        } else if (attempt === 7) {
          throw e;
        } else {
          await sleep(5_000);
        }
      }
    }

    // Two mints, 0 decimals so amounts are exact whole units.
    stakeMint = await createMint(
      provider.connection,
      authority.payer,
      authority.publicKey,
      null,
      0
    );
    rewardMint = await createMint(
      provider.connection,
      authority.payer,
      authority.publicKey,
      null,
      0
    );

    [vaultPda] = anchor.web3.PublicKey.findProgramAddressSync(
      [Buffer.from("vault"), stakeMint.toBuffer()],
      program.programId
    );
    [stakeVaultAcct] = anchor.web3.PublicKey.findProgramAddressSync(
      [Buffer.from("stake_vault"), vaultPda.toBuffer()],
      program.programId
    );
    [rewardVaultAcct] = anchor.web3.PublicKey.findProgramAddressSync(
      [Buffer.from("reward_vault"), vaultPda.toBuffer()],
      program.programId
    );

    authorityStakeAta = (
      await getOrCreateAssociatedTokenAccount(
        provider.connection,
        authority.payer,
        stakeMint,
        authority.publicKey
      )
    ).address;
    authorityRewardAta = (
      await getOrCreateAssociatedTokenAccount(
        provider.connection,
        authority.payer,
        rewardMint,
        authority.publicKey
      )
    ).address;

    const mkAta = async (
      mint: anchor.web3.PublicKey,
      owner: anchor.web3.Keypair
    ) =>
      (
        await getOrCreateAssociatedTokenAccount(
          provider.connection,
          authority.payer,
          mint,
          owner.publicKey
        )
      ).address;

    aliceStakeAta = await mkAta(stakeMint, alice);
    aliceRewardAta = await mkAta(rewardMint, alice);
    bobStakeAta = await mkAta(stakeMint, bob);
    bobRewardAta = await mkAta(rewardMint, bob);
    carolRewardAta = await mkAta(rewardMint, carol);

    // Token endowments.
    await mintTo(
      provider.connection,
      authority.payer,
      stakeMint,
      aliceStakeAta,
      authority.publicKey,
      1_000
    );
    await mintTo(
      provider.connection,
      authority.payer,
      stakeMint,
      bobStakeAta,
      authority.publicKey,
      1_000
    );
    await mintTo(
      provider.connection,
      authority.payer,
      rewardMint,
      authorityRewardAta,
      authority.publicKey,
      FUND_AMOUNT
    );
  });

  it("initializes the vault", async () => {
    await program.methods
      .initialize(REWARDS_DURATION)
      .accounts({
        authority: authority.publicKey,
        stakingMint: stakeMint,
        rewardMint: rewardMint,
      })
      .rpc();

    const vault = await program.account.vault.fetch(vaultPda);
    assert.equal(vault.authority.toBase58(), authority.publicKey.toBase58());
    assert.equal(vault.stakingMint.toBase58(), stakeMint.toBase58());
    assert.equal(vault.rewardMint.toBase58(), rewardMint.toBase58());
    assert.equal(vault.rewardsDuration.toNumber(), REWARDS_DURATION.toNumber());
    assert.equal(vault.totalStaked.toNumber(), 0);
    assert.equal(vault.rewardRate.toNumber(), 0);
  });

  it("authority funds a reward period and sets the rate", async () => {
    await program.methods
      .fundRewards(new anchor.BN(FUND_AMOUNT))
      .accounts({
        authority: authority.publicKey,
        authorityRewardAccount: authorityRewardAta,
      })
      .rpc();

    const vault = await program.account.vault.fetch(vaultPda);
    assert.equal(vault.rewardRate.toNumber(), EXPECTED_RATE);
    assert.isAbove(vault.periodFinish.toNumber(), vault.lastUpdateTime.toNumber());
    assert.equal(await balance(rewardVaultAcct), FUND_AMOUNT);
  });

  it("stake increases the user position and the pool total, exactly", async () => {
    const before = await balance(aliceStakeAta);
    await program.methods
      .stake(new anchor.BN(100))
      .accounts({
        user: alice.publicKey,
        userTokenAccount: aliceStakeAta,
      })
      .signers([alice])
      .rpc();

    const userStake = await program.account.userStake.fetch(
      userStakePda(alice.publicKey)
    );
    const vault = await program.account.vault.fetch(vaultPda);
    assert.equal(userStake.amount.toNumber(), 100);
    assert.equal(vault.totalStaked.toNumber(), 100);
    assert.equal(await balance(aliceStakeAta), before - 100);
    assert.equal(await balance(stakeVaultAcct), 100);
  });

  it("rewards accrue over time and claim pays them out", async () => {
    await sleep(4_000); // ~4 seconds as the sole staker
    const rewardBefore = await balance(aliceRewardAta);
    const vaultFundBefore = await balance(rewardVaultAcct);

    await program.methods
      .claimRewards()
      .accounts({
        user: alice.publicKey,
        userRewardAccount: aliceRewardAta,
      })
      .signers([alice])
      .rpc();

    const paid = (await balance(aliceRewardAta)) - rewardBefore;
    // Sole staker for >= 4 seconds at EXPECTED_RATE/sec, minus the
    // sub-second between stake and accrual start, plus tx latency.
    assert.isAtLeast(paid, EXPECTED_RATE * 3, "accrued rewards too low");
    assert.isAtMost(paid, EXPECTED_RATE * 10, "accrued rewards too high");
    assert.equal(await balance(rewardVaultAcct), vaultFundBefore - paid);

    const userStake = await program.account.userStake.fetch(
      userStakePda(alice.publicKey)
    );
    assert.equal(userStake.pendingRewards.toNumber(), 0);
  });

  it("a second staker earns only his pro-rata, later share", async () => {
    await program.methods
      .stake(new anchor.BN(100))
      .accounts({
        user: bob.publicKey,
        userTokenAccount: bobStakeAta,
      })
      .signers([bob])
      .rpc();

    const vault = await program.account.vault.fetch(vaultPda);
    assert.equal(vault.totalStaked.toNumber(), 200);

    await sleep(3_000);
    const bobBefore = await balance(bobRewardAta);
    await program.methods
      .claimRewards()
      .accounts({
        user: bob.publicKey,
        userRewardAccount: bobRewardAta,
      })
      .signers([bob])
      .rpc();
    const bobPaid = (await balance(bobRewardAta)) - bobBefore;

    // Bob shared the pool 50/50 for ~3 seconds: roughly half the rate.
    assert.isAtLeast(bobPaid, (EXPECTED_RATE / 2) * 2);
    assert.isAtMost(bobPaid, (EXPECTED_RATE / 2) * 6);
  });

  it("withdraw returns the exact stake", async () => {
    const before = await balance(aliceStakeAta);
    await program.methods
      .withdraw(new anchor.BN(40))
      .accounts({
        user: alice.publicKey,
        userTokenAccount: aliceStakeAta,
      })
      .signers([alice])
      .rpc();

    assert.equal(await balance(aliceStakeAta), before + 40);
    const userStake = await program.account.userStake.fetch(
      userStakePda(alice.publicKey)
    );
    assert.equal(userStake.amount.toNumber(), 60);
    const vault = await program.account.vault.fetch(vaultPda);
    assert.equal(vault.totalStaked.toNumber(), 160);
  });

  it("withdrawing more than staked fails", async () => {
    try {
      await program.methods
        .withdraw(new anchor.BN(61))
        .accounts({
          user: alice.publicKey,
          userTokenAccount: aliceStakeAta,
        })
        .signers([alice])
        .rpc();
      assert.fail("withdraw above stake should have failed");
    } catch (err) {
      assert.include(err.toString(), "InsufficientStake");
    }
  });

  it("a non-staker cannot claim rewards", async () => {
    try {
      await program.methods
        .claimRewards()
        .accounts({
          user: carol.publicKey,
          userRewardAccount: carolRewardAta,
        })
        .signers([carol])
        .rpc();
      assert.fail("non-staker claim should have failed");
    } catch (err) {
      // Carol has no UserStake PDA at all: the account cannot load.
      assert.ok(err, "expected an error");
    }
    assert.equal(await balance(carolRewardAta), 0);
  });

  it("exit returns the full stake plus remaining rewards", async () => {
    const stakeBefore = await balance(bobStakeAta);
    const rewardBefore = await balance(bobRewardAta);

    await program.methods
      .exit()
      .accounts({
        user: bob.publicKey,
        userTokenAccount: bobStakeAta,
        userRewardAccount: bobRewardAta,
      })
      .signers([bob])
      .rpc();

    assert.equal((await balance(bobStakeAta)) - stakeBefore, 100);
    assert.isAbove((await balance(bobRewardAta)) - rewardBefore, 0);
    const userStake = await program.account.userStake.fetch(
      userStakePda(bob.publicKey)
    );
    assert.equal(userStake.amount.toNumber(), 0);
    assert.equal(userStake.pendingRewards.toNumber(), 0);
  });
});
