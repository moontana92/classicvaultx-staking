//! Runs the contract on a simulated chain with the real Token-2022 program.
use anchor_lang::{
    solana_program::{account_info::AccountInfo, entrypoint::ProgramResult, instruction::Instruction, system_instruction},
    system_program, AccountDeserialize, InstructionData, ToAccountMetas,
};
use anchor_spl::token_2022::spl_token_2022::{
    self,
    extension::{metadata_pointer, transfer_fee, ExtensionType, StateWithExtensions},
    state::{Account as Token, Mint},
};
use classicvaultx_staking::{accounts as acc, instruction as ix, Pool, Position, ID, LOCK_SECONDS};
use solana_program_test::{processor, ProgramTest, ProgramTestContext};
use solana_sdk::{
    clock::Clock, pubkey::Pubkey, signature::Keypair, signer::Signer, transaction::Transaction,
};

const T22: Pubkey = spl_token_2022::ID;
const DAY: i64 = 86_400;
const SOLC: u64 = 1_000_000;
const SOL: u64 = 1_000_000_000;

// The test runtime's lifetimes are looser than Anchor's; the accounts live for the whole call.
fn entry(id: &Pubkey, accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    let accounts = Box::leak(Box::new(accounts.to_vec()));
    classicvaultx_staking::entry(id, unsafe { std::mem::transmute(&accounts[..]) }, data)
}

#[derive(Clone, Copy, PartialEq)]
enum Kind { Good, Fee, Freeze, Delegate }

struct World {
    ctx: ProgramTestContext,
    mint: Pubkey,
    pool: Pubkey,
    n: u32,
}

struct User { key: Keypair, token: Pubkey }

fn pda(parts: &[&[u8]]) -> Pubkey { Pubkey::find_program_address(parts, &ID).0 }

impl World {
    async fn new(kind: Kind) -> (Self, User) {
        let mut test = ProgramTest::new("classicvaultx_staking", ID, processor!(entry));
        // TEST_COMPILED=1 runs the real on-chain file instead of the source.
        test.prefer_bpf(std::env::var("TEST_COMPILED").is_ok());
        let ctx = test.start_with_context().await;
        let admin_key = ctx.payer.insecure_clone();
        let mint = Keypair::new();
        let mut w = World { ctx, mint: mint.pubkey(), pool: Pubkey::default(), n: 0 };
        let me = admin_key.pubkey();
        let ext = match kind {
            Kind::Fee => ExtensionType::TransferFeeConfig,
            Kind::Delegate => ExtensionType::PermanentDelegate,
            _ => ExtensionType::MetadataPointer,
        };
        let len = ExtensionType::try_calculate_account_len::<Mint>(&[ext]).unwrap();
        let mut ixs = vec![system_instruction::create_account(&me, &w.mint, SOL, len as u64, &T22)];
        ixs.push(match kind {
            Kind::Fee => transfer_fee::instruction::initialize_transfer_fee_config(&T22, &w.mint, None, None, 100, 1000).unwrap(),
            Kind::Delegate => spl_token_2022::instruction::initialize_permanent_delegate(&T22, &w.mint, &me).unwrap(),
            _ => metadata_pointer::instruction::initialize(&T22, &w.mint, None, Some(w.mint)).unwrap(),
        });
        let freeze = (kind == Kind::Freeze).then_some(&me);
        ixs.push(spl_token_2022::instruction::initialize_mint2(&T22, &w.mint, &me, freeze, 6).unwrap());
        w.send(&ixs, &[&mint]).await.unwrap();
        w.pool = pda(&[b"pool", w.mint.as_ref(), me.as_ref()]);
        let token = w.token_account(&me).await;
        (w, User { key: admin_key, token })
    }

    async fn ready() -> (Self, User) {
        let (mut w, admin) = Self::new(Kind::Good).await;
        w.init(&admin).await.unwrap();
        w.mint_to(&admin.token, 10_000_000 * SOLC).await;
        (w, admin)
    }

    async fn send(&mut self, ixs: &[Instruction], signers: &[&Keypair]) -> Result<(), String> {
        self.n += 1;
        let payer = self.ctx.payer.insecure_clone();
        // A unique, harmless transfer keeps repeated transactions distinct.
        let mut all = ixs.to_vec();
        all.push(system_instruction::transfer(&payer.pubkey(), &payer.pubkey(), self.n as u64));
        let hash = self.ctx.banks_client.get_latest_blockhash().await.unwrap();
        let mut keys = vec![&payer];
        keys.extend(signers.iter().filter(|k| k.pubkey() != payer.pubkey()));
        let tx = Transaction::new_signed_with_payer(&all, Some(&payer.pubkey()), &keys, hash);
        self.ctx.banks_client.process_transaction(tx).await.map_err(|e| format!("{e:?}"))
    }

    async fn token_account(&mut self, owner: &Pubkey) -> Pubkey {
        let k = Keypair::new();
        let me = self.ctx.payer.pubkey();
        let ixs = [
            system_instruction::create_account(&me, &k.pubkey(), SOL / 100, 300, &T22),
            spl_token_2022::instruction::initialize_account3(&T22, &k.pubkey(), &self.mint, owner).unwrap(),
        ];
        // Exact size matters to Token-2022.
        let len = if self.has_fee().await { ExtensionType::try_calculate_account_len::<Token>(&[ExtensionType::TransferFeeAmount]).unwrap() } else { 165 };
        let create = system_instruction::create_account(&me, &k.pubkey(), SOL / 100, len as u64, &T22);
        self.send(&[create, ixs[1].clone()], &[&k]).await.unwrap();
        k.pubkey()
    }

    async fn has_fee(&mut self) -> bool {
        use spl_token_2022::extension::BaseStateWithExtensions;
        let a = self.ctx.banks_client.get_account(self.mint).await.unwrap().unwrap();
        StateWithExtensions::<Mint>::unpack(&a.data).unwrap().get_extension_types().unwrap().contains(&ExtensionType::TransferFeeConfig)
    }

    async fn mint_to(&mut self, to: &Pubkey, amount: u64) {
        let me = self.ctx.payer.pubkey();
        let i = spl_token_2022::instruction::mint_to(&T22, &self.mint, to, &me, &[], amount).unwrap();
        self.send(&[i], &[]).await.unwrap();
    }

    async fn user(&mut self, solc: u64) -> User {
        let key = Keypair::new();
        let me = self.ctx.payer.pubkey();
        self.send(&[system_instruction::transfer(&me, &key.pubkey(), SOL)], &[]).await.unwrap();
        let token = self.token_account(&key.pubkey()).await;
        if solc > 0 { self.mint_to(&token, solc).await; }
        User { key, token }
    }

    async fn init(&mut self, admin: &User) -> Result<(), String> {
        let a = acc::InitializePool {
            authority: admin.key.pubkey(), stake_mint: self.mint, pool: self.pool,
            stake_vault: self.v(b"stake_vault"), reward_vault: self.v(b"reward_vault"), sol_vault: self.v(b"sol_vault"),
            token_program: T22, system_program: system_program::ID,
        };
        self.send(&[mk(a, ix::InitializePool {})], &[&admin.key]).await
    }

    fn v(&self, name: &[u8]) -> Pubkey { pda(&[name, self.pool.as_ref()]) }
    fn position(&self, owner: &Pubkey, id: u64) -> Pubkey { pda(&[b"position", self.pool.as_ref(), owner.as_ref(), &id.to_le_bytes()]) }

    async fn stake(&mut self, u: &User, id: u64, amount: u64) -> Result<(), String> {
        let owner = u.key.pubkey();
        let a = acc::Stake {
            owner, pool: self.pool, stake_mint: self.mint, stake_vault: self.v(b"stake_vault"), owner_token: u.token,
            staker: pda(&[b"staker", self.pool.as_ref(), owner.as_ref()]), position: self.position(&owner, id),
            token_program: T22, system_program: system_program::ID,
        };
        self.send(&[mk(a, ix::Stake { amount })], &[&u.key]).await
    }

    fn settle(&self, signer: &User, position: Pubkey) -> acc::Settle {
        acc::Settle {
            owner: signer.key.pubkey(), pool: self.pool, position, stake_mint: self.mint,
            stake_vault: self.v(b"stake_vault"), reward_vault: self.v(b"reward_vault"), sol_vault: self.v(b"sol_vault"),
            owner_token: signer.token, token_program: T22, system_program: system_program::ID,
        }
    }

    async fn claim(&mut self, u: &User, id: u64) -> Result<(), String> {
        let a = self.settle(u, self.position(&u.key.pubkey(), id));
        self.send(&[mk(a, ix::Claim {})], &[&u.key]).await
    }

    async fn unstake(&mut self, u: &User, id: u64) -> Result<(), String> {
        let a = self.settle(u, self.position(&u.key.pubkey(), id));
        self.send(&[mk(a, ix::Unstake {})], &[&u.key]).await
    }

    async fn fund_token(&mut self, by: &User, amount: u64, days: i64) -> Result<(), String> {
        let a = acc::FundToken { authority: by.key.pubkey(), pool: self.pool, stake_mint: self.mint, reward_vault: self.v(b"reward_vault"), authority_token: by.token, token_program: T22 };
        self.send(&[mk(a, ix::FundTokenRewards { amount, duration: days * DAY })], &[&by.key]).await
    }

    async fn fund_sol(&mut self, by: &User, lamports: u64, days: i64) -> Result<(), String> {
        let a = acc::FundSol { authority: by.key.pubkey(), pool: self.pool, sol_vault: self.v(b"sol_vault"), system_program: system_program::ID };
        self.send(&[mk(a, ix::FundSolRewards { lamports, duration: days * DAY })], &[&by.key]).await
    }

    async fn pause(&mut self, by: &User, paused: bool) -> Result<(), String> {
        let a = acc::Admin { authority: by.key.pubkey(), pool: self.pool };
        self.send(&[mk(a, ix::SetPaused { paused })], &[&by.key]).await
    }

    async fn forward(&mut self, seconds: i64) {
        let mut c: Clock = self.ctx.banks_client.get_sysvar().await.unwrap();
        c.unix_timestamp += seconds;
        self.ctx.set_sysvar(&c);
    }

    async fn tokens(&mut self, account: Pubkey) -> u64 {
        let a = self.ctx.banks_client.get_account(account).await.unwrap().unwrap();
        StateWithExtensions::<Token>::unpack(&a.data).unwrap().base.amount
    }
    async fn sol(&mut self, account: Pubkey) -> u64 { self.ctx.banks_client.get_balance(account).await.unwrap() }
    async fn pool_state(&mut self) -> Pool {
        let a = self.ctx.banks_client.get_account(self.pool).await.unwrap().unwrap();
        Pool::try_deserialize(&mut a.data.as_slice()).unwrap()
    }
}

fn mk(a: impl ToAccountMetas, d: impl InstructionData) -> Instruction {
    Instruction { program_id: ID, accounts: a.to_account_metas(None), data: d.data() }
}
fn close_to(a: u64, b: u64, tolerance: u64) { assert!(a.abs_diff(b) <= tolerance, "{a} is not close to {b}"); }
/// Anchor custom errors start at 6000, in the order of `StakingError`.
fn custom(r: Result<(), String>, n: u32) { let e = r.unwrap_err(); assert!(e.contains(&format!("Custom({})", 6000 + n)), "{e}"); }

#[tokio::test]
async fn full_cycle_pays_both_rewards_and_returns_the_stake() {
    let (mut w, admin) = World::ready().await;
    let a = w.user(1_000 * SOLC).await;
    let b = w.user(1_000 * SOLC).await;
    w.stake(&a, 0, 1_000 * SOLC).await.unwrap();
    w.fund_token(&admin, 900 * SOLC, 90).await.unwrap();
    w.fund_sol(&admin, 9 * SOL, 90).await.unwrap();

    // First half alone, second half shared equally: 75% / 25%.
    w.forward(45 * DAY).await;
    w.stake(&b, 0, 1_000 * SOLC).await.unwrap();
    custom(w.unstake(&a, 0).await, 2); // StillLocked
    w.forward(45 * DAY - 60).await;
    custom(w.unstake(&a, 0).await, 2); // one minute early
    w.forward(60).await;

    let sol_before = w.sol(a.key.pubkey()).await;
    w.unstake(&a, 0).await.unwrap();
    close_to(w.tokens(a.token).await, 1_000 * SOLC + 675 * SOLC, 200);
    close_to(w.sol(a.key.pubkey()).await - sol_before, 6_750_000_000, 5_000_000); // plus returned account rent
    custom(w.unstake(&b, 0).await, 2);
    w.claim(&b, 0).await.unwrap();
    close_to(w.tokens(b.token).await, 225 * SOLC, 200);
    w.forward(LOCK_SECONDS).await;
    w.unstake(&b, 0).await.unwrap();
    close_to(w.tokens(b.token).await, 1_225 * SOLC, 200);
    let vault = w.v(b"stake_vault");
    assert_eq!(w.tokens(vault).await, 0);
    assert_eq!(w.pool_state().await.total_staked, 0);
    assert!(w.unstake(&a, 0).await.is_err(), "a stake can only be withdrawn once");
}

#[tokio::test]
async fn unfunded_pool_pays_nothing_and_returns_the_exact_stake() {
    let (mut w, _) = World::ready().await;
    let a = w.user(500 * SOLC).await;
    w.stake(&a, 0, 300 * SOLC).await.unwrap();
    w.stake(&a, 1, 200 * SOLC).await.unwrap();
    w.forward(LOCK_SECONDS).await;
    w.unstake(&a, 1).await.unwrap();
    w.unstake(&a, 0).await.unwrap();
    assert_eq!(w.tokens(a.token).await, 500 * SOLC);
}

#[tokio::test]
async fn rewards_wait_while_nobody_is_staking() {
    let (mut w, admin) = World::ready().await;
    w.fund_token(&admin, 100 * SOLC, 10).await.unwrap();
    w.forward(30 * DAY).await;
    let a = w.user(10 * SOLC).await;
    w.stake(&a, 0, 10 * SOLC).await.unwrap();
    w.forward(11 * DAY).await;
    w.claim(&a, 0).await.unwrap();
    close_to(w.tokens(a.token).await, 100 * SOLC, 200);
}

#[tokio::test]
async fn pausing_never_traps_a_stake() {
    let (mut w, admin) = World::ready().await;
    let a = w.user(20 * SOLC).await;
    w.stake(&a, 0, 10 * SOLC).await.unwrap();
    w.pause(&admin, true).await.unwrap();
    custom(w.stake(&a, 1, 10 * SOLC).await, 1); // Paused
    w.claim(&a, 0).await.unwrap();
    w.forward(LOCK_SECONDS).await;
    w.unstake(&a, 0).await.unwrap();
    assert_eq!(w.tokens(a.token).await, 20 * SOLC);
}

#[tokio::test]
async fn strangers_and_the_admin_cannot_touch_someone_elses_stake() {
    let (mut w, admin) = World::ready().await;
    let a = w.user(100 * SOLC).await;
    let thief = w.user(100 * SOLC).await;
    w.stake(&a, 0, 100 * SOLC).await.unwrap();
    w.fund_token(&admin, 90 * SOLC, 90).await.unwrap();
    w.forward(LOCK_SECONDS).await;
    let position = w.position(&a.key.pubkey(), 0);
    for who in [&thief, &admin] {
        let s = w.settle(who, position);
        assert!(w.send(&[mk(s, ix::Unstake {})], &[&who.key]).await.is_err());
        let s = w.settle(who, position);
        assert!(w.send(&[mk(s, ix::Claim {})], &[&who.key]).await.is_err());
    }
    // Rewards must come from the reward vault, never from other people's stakes.
    let mut s = w.settle(&a, position);
    s.reward_vault = w.v(b"stake_vault");
    assert!(w.send(&[mk(s, ix::Claim {})], &[&a.key]).await.is_err());
    // The owner cannot be tricked into paying out to a stranger's account.
    let mut s = w.settle(&a, position);
    s.owner_token = thief.token;
    assert!(w.send(&[mk(s, ix::Unstake {})], &[&a.key]).await.is_err());
    // Without the owner's signature nothing moves.
    let mut i = mk(w.settle(&a, position), ix::Unstake {});
    i.accounts[0].is_signer = false;
    assert!(w.send(&[i], &[]).await.is_err());
    let vault = w.v(b"stake_vault");
    assert_eq!(w.tokens(vault).await, 100 * SOLC);
    w.unstake(&a, 0).await.unwrap();
}

#[tokio::test]
async fn admin_actions_need_the_admin() {
    let (mut w, admin) = World::ready().await;
    let x = w.user(100 * SOLC).await;
    custom(w.fund_token(&x, SOLC, 90).await, 0);
    custom(w.fund_sol(&x, SOL / 10, 90).await, 0);
    custom(w.pause(&x, true).await, 0);
    custom(w.fund_token(&admin, SOLC, 0).await, 4); // BadDuration
    assert!(w.init(&admin).await.is_err(), "a pool cannot be created twice");

    // Handover needs both sides.
    let accept = acc::AcceptAuthority { new_authority: x.key.pubkey(), pool: w.pool };
    custom(w.send(&[mk(accept, ix::AcceptAuthority {})], &[&x.key]).await, 0);
    let a = acc::Admin { authority: admin.key.pubkey(), pool: w.pool };
    w.send(&[mk(a, ix::ProposeAuthority { new_authority: Some(x.key.pubkey()) })], &[&admin.key]).await.unwrap();
    let accept = acc::AcceptAuthority { new_authority: x.key.pubkey(), pool: w.pool };
    w.send(&[mk(accept, ix::AcceptAuthority {})], &[&x.key]).await.unwrap();
    custom(w.pause(&admin, true).await, 0);
    // Payouts keep working after the handover.
    w.fund_token(&x, 90 * SOLC, 90).await.unwrap();
    let a = w.user(SOLC).await;
    w.stake(&a, 0, SOLC).await.unwrap();
    w.forward(LOCK_SECONDS).await;
    w.unstake(&a, 0).await.unwrap();
    assert!(w.tokens(a.token).await > 80 * SOLC);
}

#[tokio::test]
async fn a_top_up_cannot_slow_running_rewards() {
    let (mut w, admin) = World::ready().await;
    let a = w.user(SOLC).await;
    w.stake(&a, 0, SOLC).await.unwrap();
    w.fund_token(&admin, 90 * SOLC, 90).await.unwrap();
    custom(w.fund_token(&admin, 1, 365).await, 5); // RateWouldDrop
    w.fund_token(&admin, 90 * SOLC, 90).await.unwrap();
}

#[tokio::test]
async fn unsafe_tokens_are_refused() {
    for kind in [Kind::Fee, Kind::Freeze, Kind::Delegate] {
        let (mut w, admin) = World::new(kind).await;
        custom(w.init(&admin).await, 6); // UnsupportedMint
    }
}

#[tokio::test]
async fn position_records_the_90_day_lock() {
    let (mut w, _) = World::ready().await;
    let a = w.user(SOLC).await;
    w.stake(&a, 0, SOLC).await.unwrap();
    let c: Clock = w.ctx.banks_client.get_sysvar().await.unwrap();
    let k = w.position(&a.key.pubkey(), 0);
    let acc = w.ctx.banks_client.get_account(k).await.unwrap().unwrap();
    let p = Position::try_deserialize(&mut acc.data.as_slice()).unwrap();
    close_to(p.unlock_at as u64, (c.unix_timestamp + 90 * DAY) as u64, 5);
}
