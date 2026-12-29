//! Runs the contract on a simulated chain with the real token programs.
use anchor_lang::{
    solana_program::{account_info::AccountInfo, entrypoint::ProgramResult, instruction::Instruction, system_instruction},
    system_program, AccountDeserialize, InstructionData, ToAccountMetas,
};
use anchor_spl::associated_token::{get_associated_token_address_with_program_id, spl_associated_token_account::instruction::create_associated_token_account};
use anchor_spl::token_2022::spl_token_2022::{
    self,
    extension::{metadata_pointer, transfer_fee, ExtensionType, StateWithExtensions},
    state::{Account as Token, Mint},
};
use classicvaultx_staking::{accounts as acc, instruction as ix, reward_for, Access, Pool, Position, Term, ID};
use solana_program_test::{processor, ProgramTest, ProgramTestContext};
use solana_sdk::{clock::Clock, pubkey::Pubkey, signature::Keypair, signer::Signer, transaction::Transaction};

const T22: Pubkey = spl_token_2022::ID;
const CLASSIC: Pubkey = anchor_spl::token::ID;
const DAY: i64 = 86_400;
const ONE: u64 = 1_000_000;
const SOL: u64 = 1_000_000_000;
const SAME: u64 = 1_000_000_000; // price when stake and reward are the same token
const TERMS: [Term; 3] =
    [Term { seconds: 7 * DAY, bps: 1500 }, Term { seconds: 14 * DAY, bps: 2500 }, Term { seconds: 30 * DAY, bps: 3500 }];

// The test runtime's lifetimes are looser than Anchor's; the accounts live for the whole call.
fn entry(id: &Pubkey, accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    let accounts = Box::leak(Box::new(accounts.to_vec()));
    classicvaultx_staking::entry(id, unsafe { std::mem::transmute(&accounts[..]) }, data)
}

#[derive(Clone, Copy)]
struct Coin { mint: Pubkey, program: Pubkey }
#[derive(Clone, Copy, PartialEq)]
enum Kind { Good, Classic, Fee, Freeze, Delegate }
struct User { key: Keypair, stake: Pubkey, reward: Pubkey }
struct World { ctx: ProgramTestContext, stake: Coin, reward: Coin, pool: Pubkey, n: u64 }

fn pda(parts: &[&[u8]]) -> Pubkey { Pubkey::find_program_address(parts, &ID).0 }
fn mk(a: impl ToAccountMetas, d: impl InstructionData) -> Instruction {
    Instruction { program_id: ID, accounts: a.to_account_metas(None), data: d.data() }
}
/// Anchor custom errors start at 6000, in the order of `StakingError`.
fn custom(r: Result<(), String>, n: u32) { let e = r.unwrap_err(); assert!(e.contains(&format!("Custom({})", 6000 + n)), "{e}"); }
const NOT_AUTHORITY: u32 = 0; const CLOSED: u32 = 1; const OWNER_ONLY: u32 = 2; const LOCKED: u32 = 3;
const TOO_SMALL: u32 = 4; const CHANGED: u32 = 5; const BUDGET: u32 = 6; const BAD_OFFER: u32 = 7; const BAD_MINT: u32 = 8;

impl World {
    async fn start() -> Self {
        let mut test = ProgramTest::new("classicvaultx_staking", ID, processor!(entry));
        // TEST_COMPILED=1 runs the real on-chain file instead of the source.
        test.prefer_bpf(std::env::var("TEST_COMPILED").is_ok());
        let none = Coin { mint: Pubkey::default(), program: T22 };
        World { ctx: test.start_with_context().await, stake: none, reward: none, pool: Pubkey::default(), n: 0 }
    }

    /// Pool with `budget` rewards. `cross` stakes a classic token and pays a Token-2022 one.
    async fn ready(cross: bool, budget: u64) -> (Self, User) {
        let mut w = Self::start().await;
        w.reward = w.coin(Kind::Good).await;
        w.stake = if cross { w.coin(Kind::Classic).await } else { w.reward };
        let key = w.ctx.payer.insecure_clone();
        let admin = w.accounts_for(key).await;
        w.init(&admin, SAME, TERMS).await.unwrap();
        if budget > 0 { let v = w.v(b"reward_vault"); w.mint(w.reward, v, budget).await; }
        (w, admin)
    }

    async fn send(&mut self, ixs: &[Instruction], signers: &[&Keypair]) -> Result<(), String> {
        self.n += 1;
        let payer = self.ctx.payer.insecure_clone();
        // A unique, harmless transfer keeps repeated transactions distinct.
        let mut all = ixs.to_vec();
        all.push(system_instruction::transfer(&payer.pubkey(), &payer.pubkey(), self.n));
        let hash = self.ctx.banks_client.get_latest_blockhash().await.unwrap();
        let mut keys = vec![&payer];
        keys.extend(signers.iter().filter(|k| k.pubkey() != payer.pubkey()));
        let tx = Transaction::new_signed_with_payer(&all, Some(&payer.pubkey()), &keys, hash);
        self.ctx.banks_client.process_transaction(tx).await.map_err(|e| format!("{e:?}"))
    }

    async fn coin(&mut self, kind: Kind) -> Coin {
        let (k, me) = (Keypair::new(), self.ctx.payer.pubkey());
        let c = Coin { mint: k.pubkey(), program: if kind == Kind::Classic { CLASSIC } else { T22 } };
        let ext: &[ExtensionType] = match kind {
            Kind::Classic => &[],
            Kind::Fee => &[ExtensionType::TransferFeeConfig],
            Kind::Delegate => &[ExtensionType::PermanentDelegate],
            _ => &[ExtensionType::MetadataPointer],
        };
        let len = ExtensionType::try_calculate_account_len::<Mint>(ext).unwrap();
        let mut ixs = vec![system_instruction::create_account(&me, &c.mint, SOL, len as u64, &c.program)];
        match kind {
            Kind::Classic => {}
            Kind::Fee => ixs.push(transfer_fee::instruction::initialize_transfer_fee_config(&T22, &c.mint, None, None, 100, 1000).unwrap()),
            Kind::Delegate => ixs.push(spl_token_2022::instruction::initialize_permanent_delegate(&T22, &c.mint, &me).unwrap()),
            _ => ixs.push(metadata_pointer::instruction::initialize(&T22, &c.mint, None, Some(c.mint)).unwrap()),
        }
        let freeze = (kind == Kind::Freeze).then_some(&me);
        ixs.push(spl_token_2022::instruction::initialize_mint2(&c.program, &c.mint, &me, freeze, 6).unwrap());
        self.send(&ixs, &[&k]).await.unwrap();
        c
    }

    async fn token_account(&mut self, c: Coin, owner: &Pubkey) -> Pubkey {
        let me = self.ctx.payer.pubkey();
        self.send(&[create_associated_token_account(&me, owner, &c.mint, &c.program)], &[]).await.unwrap();
        get_associated_token_address_with_program_id(owner, &c.mint, &c.program)
    }

    async fn accounts_for(&mut self, key: Keypair) -> User {
        let stake = self.token_account(self.stake, &key.pubkey()).await;
        let reward = if self.stake.mint == self.reward.mint { stake } else { self.token_account(self.reward, &key.pubkey()).await };
        User { key, stake, reward }
    }

    async fn user(&mut self, amount: u64) -> User {
        let key = Keypair::new();
        let me = self.ctx.payer.pubkey();
        self.send(&[system_instruction::transfer(&me, &key.pubkey(), SOL)], &[]).await.unwrap();
        let u = self.accounts_for(key).await;
        self.mint(self.stake, u.stake, amount).await;
        u
    }

    async fn mint(&mut self, c: Coin, to: Pubkey, amount: u64) {
        let me = self.ctx.payer.pubkey();
        let i = spl_token_2022::instruction::mint_to(&c.program, &c.mint, &to, &me, &[], amount).unwrap();
        self.send(&[i], &[]).await.unwrap();
    }

    fn v(&self, name: &[u8]) -> Pubkey { pda(&[name, self.pool.as_ref()]) }
    fn position(&self, owner: &Pubkey, id: u64) -> Pubkey { pda(&[b"position", self.pool.as_ref(), owner.as_ref(), &id.to_le_bytes()]) }

    async fn init(&mut self, admin: &User, price: u64, terms: [Term; 3]) -> Result<(), String> {
        let me = admin.key.pubkey();
        self.pool = pda(&[b"pool", self.stake.mint.as_ref(), self.reward.mint.as_ref(), me.as_ref()]);
        let a = acc::InitializePool {
            authority: me, stake_mint: self.stake.mint, reward_mint: self.reward.mint, pool: self.pool,
            stake_vault: self.v(b"stake_vault"), reward_vault: self.v(b"reward_vault"),
            stake_token_program: self.stake.program, reward_token_program: self.reward.program, system_program: system_program::ID,
        };
        self.send(&[mk(a, ix::InitializePool { price, terms })], &[&admin.key]).await
    }

    async fn stake_with(&mut self, u: &User, id: u64, amount: u64, term: u8, lock_seconds: i64, min_reward: u64) -> Result<(), String> {
        let owner = u.key.pubkey();
        let a = acc::Stake {
            owner, pool: self.pool, stake_mint: self.stake.mint, stake_vault: self.v(b"stake_vault"), reward_vault: self.v(b"reward_vault"),
            owner_stake_token: u.stake, staker: pda(&[b"staker", self.pool.as_ref(), owner.as_ref()]), position: self.position(&owner, id),
            stake_token_program: self.stake.program, system_program: system_program::ID,
        };
        self.send(&[mk(a, ix::Stake { amount, term, lock_seconds, min_reward })], &[&u.key]).await
    }
    async fn stake(&mut self, u: &User, id: u64, amount: u64, term: u8) -> Result<(), String> {
        self.stake_with(u, id, amount, term, TERMS[term as usize].seconds, 0).await
    }

    fn unstake_accounts(&self, u: &User, position: Pubkey) -> acc::Unstake {
        acc::Unstake {
            caller: u.key.pubkey(), owner: u.key.pubkey(), pool: self.pool, position, stake_mint: self.stake.mint, reward_mint: self.reward.mint,
            stake_vault: self.v(b"stake_vault"), reward_vault: self.v(b"reward_vault"), owner_stake_token: u.stake, owner_reward_token: u.reward,
            stake_token_program: self.stake.program, reward_token_program: self.reward.program,
        }
    }
    async fn unstake(&mut self, u: &User, id: u64) -> Result<(), String> {
        let a = self.unstake_accounts(u, self.position(&u.key.pubkey(), id));
        self.send(&[mk(a, ix::Unstake {})], &[&u.key]).await
    }
    async fn withdraw(&mut self, u: &User, amount: u64) -> Result<(), String> {
        let a = acc::WithdrawBudget { authority: u.key.pubkey(), pool: self.pool, reward_mint: self.reward.mint, reward_vault: self.v(b"reward_vault"), authority_reward_token: u.reward, reward_token_program: self.reward.program };
        self.send(&[mk(a, ix::WithdrawFreeBudget { amount })], &[&u.key]).await
    }
    async fn admin(&mut self, u: &User, d: impl InstructionData) -> Result<(), String> {
        let a = acc::Admin { authority: u.key.pubkey(), pool: self.pool };
        self.send(&[mk(a, d)], &[&u.key]).await
    }
    async fn open(&mut self, admin: &User) { self.admin(admin, ix::SetAccess { access: Access::Open }).await.unwrap() }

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
    async fn state(&mut self) -> Pool {
        let a = self.ctx.banks_client.get_account(self.pool).await.unwrap().unwrap();
        Pool::try_deserialize(&mut a.data.as_slice()).unwrap()
    }
}

#[tokio::test]
async fn each_lock_pays_its_exact_rate() {
    let (mut w, admin) = World::ready(false, 10_000 * ONE).await;
    w.open(&admin).await;
    let u = w.user(3_000 * ONE).await;
    for term in 0..3 { w.stake(&u, term as u64, 1_000 * ONE, term).await.unwrap(); }
    assert_eq!(w.tokens(u.stake).await, 0);
    let mut have = 0;
    for (id, (days, reward)) in [(7, 150), (7, 250), (16, 350)].into_iter().enumerate() {
        w.forward(days * DAY - 60).await;
        custom(w.unstake(&u, id as u64).await, LOCKED); // one minute early
        w.forward(60).await;
        w.unstake(&u, id as u64).await.unwrap();
        have += (1_000 + reward) * ONE;
        assert_eq!(w.tokens(u.stake).await, have);
        assert!(w.unstake(&u, id as u64).await.is_err(), "a stake can only be withdrawn once");
    }
    let s = w.state().await;
    assert_eq!((s.total_staked, s.reserved_rewards), (0, 0));
}

#[tokio::test]
async fn stake_one_token_and_earn_another() {
    let (mut w, admin) = World::ready(true, 1_000 * ONE).await;
    // 1 staked token is worth 2 reward tokens.
    w.admin(&admin, ix::SetOffer { price: 2 * SAME, terms: TERMS }).await.unwrap();
    w.open(&admin).await;
    let u = w.user(100 * ONE).await;
    w.stake(&u, 0, 100 * ONE, 0).await.unwrap();
    w.forward(7 * DAY).await;
    w.unstake(&u, 0).await.unwrap();
    assert_eq!((w.tokens(u.stake).await, w.tokens(u.reward).await), (100 * ONE, 30 * ONE));
}

#[tokio::test]
async fn test_mode_lets_only_the_owner_stake() {
    let (mut w, admin) = World::ready(false, 1_000 * ONE).await;
    let u = w.user(100 * ONE).await;
    custom(w.stake(&u, 0, 100 * ONE, 0).await, OWNER_ONLY);
    w.mint(w.stake, admin.stake, 100 * ONE).await;
    w.stake(&admin, 0, 100 * ONE, 0).await.unwrap();
    w.forward(7 * DAY).await;
    w.unstake(&admin, 0).await.unwrap();
    assert_eq!(w.tokens(admin.stake).await, 115 * ONE);
    w.admin(&admin, ix::SetAccess { access: Access::Closed }).await.unwrap();
    custom(w.stake(&admin, 1, ONE, 0).await, CLOSED);
}

#[tokio::test]
async fn rewards_are_never_promised_beyond_the_budget() {
    let (mut w, admin) = World::ready(false, 150 * ONE).await;
    w.open(&admin).await;
    let u = w.user(2_000 * ONE).await;
    custom(w.stake(&u, 0, 1_001 * ONE, 0).await, BUDGET);
    w.stake(&u, 0, 1_000 * ONE, 0).await.unwrap();
    custom(w.stake(&u, 1, ONE, 0).await, BUDGET);
    custom(w.withdraw(&admin, 1).await, BUDGET); // promised rewards cannot be taken back
    let v = w.v(b"reward_vault");
    w.mint(w.reward, v, 10 * ONE).await;
    custom(w.withdraw(&admin, 10 * ONE + 1).await, BUDGET);
    w.withdraw(&admin, 10 * ONE).await.unwrap();
    w.forward(7 * DAY).await;
    w.unstake(&u, 0).await.unwrap();
    assert_eq!(w.tokens(u.stake).await, 2_150 * ONE);
}

#[tokio::test]
async fn owner_changes_never_affect_existing_stakes() {
    let (mut w, admin) = World::ready(false, 1_000 * ONE).await;
    w.open(&admin).await;
    let u = w.user(200 * ONE).await;
    w.stake(&u, 0, 100 * ONE, 0).await.unwrap();
    let worse = [Term { seconds: 365 * DAY, bps: 1 }; 3];
    w.admin(&admin, ix::SetOffer { price: 1_000_000, terms: worse }).await.unwrap();
    // Someone who still sees the old offer is protected.
    custom(w.stake(&u, 1, 100 * ONE, 0).await, CHANGED);
    custom(w.stake_with(&u, 1, 100 * ONE, 0, 365 * DAY, 15 * ONE).await, CHANGED);
    w.admin(&admin, ix::SetAccess { access: Access::Closed }).await.unwrap();
    w.forward(7 * DAY).await;
    w.unstake(&u, 0).await.unwrap();
    assert_eq!(w.tokens(u.stake).await, 215 * ONE);
}

#[tokio::test]
async fn strangers_and_the_owner_cannot_touch_someone_elses_stake() {
    let (mut w, admin) = World::ready(false, 100 * ONE).await;
    w.open(&admin).await;
    let a = w.user(100 * ONE).await;
    let thief = w.user(100 * ONE).await;
    w.stake(&a, 0, 100 * ONE, 0).await.unwrap();
    w.forward(7 * DAY).await;
    let position = w.position(&a.key.pubkey(), 0);
    for who in [&thief, &admin] {
        // Claiming to be the staker, or triggering the payout but redirecting it, both fail.
        let s = w.unstake_accounts(who, position);
        assert!(w.send(&[mk(s, ix::Unstake {})], &[&who.key]).await.is_err());
        for i in 0..3 {
            let mut s = w.unstake_accounts(&a, position);
            s.caller = who.key.pubkey();
            match i { 0 => s.owner_stake_token = who.stake, 1 => s.owner_reward_token = who.reward, _ => s.owner = who.key.pubkey() }
            assert!(w.send(&[mk(s, ix::Unstake {})], &[&who.key]).await.is_err());
        }
    }
    let mut s = w.unstake_accounts(&a, position);
    s.owner_stake_token = thief.stake;
    assert!(w.send(&[mk(s, ix::Unstake {})], &[&a.key]).await.is_err());
    let mut s = w.unstake_accounts(&a, position);
    s.reward_vault = w.v(b"stake_vault");
    assert!(w.send(&[mk(s, ix::Unstake {})], &[&a.key]).await.is_err());
    let mut i = mk(w.unstake_accounts(&a, position), ix::Unstake {});
    i.accounts[0].is_signer = false;
    assert!(w.send(&[i], &[]).await.is_err());
    // The owner cannot point a budget withdrawal at the stakes.
    let bad = acc::WithdrawBudget { authority: admin.key.pubkey(), pool: w.pool, reward_mint: w.reward.mint, reward_vault: w.v(b"stake_vault"), authority_reward_token: admin.reward, reward_token_program: T22 };
    assert!(w.send(&[mk(bad, ix::WithdrawFreeBudget { amount: ONE })], &[&admin.key]).await.is_err());
    let vault = w.v(b"stake_vault");
    assert_eq!(w.tokens(vault).await, 100 * ONE);
    w.unstake(&a, 0).await.unwrap();
}

#[tokio::test]
async fn anyone_can_trigger_a_finished_payout_but_only_the_staker_receives_it() {
    let (mut w, admin) = World::ready(true, 100 * ONE).await;
    w.open(&admin).await;
    let a = w.user(100 * ONE).await;
    let bot = w.user(1).await;
    w.stake(&a, 0, 100 * ONE, 0).await.unwrap();
    let position = w.position(&a.key.pubkey(), 0);
    let by_bot = |w: &World| { let mut s = w.unstake_accounts(&a, position); s.caller = bot.key.pubkey(); mk(s, ix::Unstake {}) };
    let early = by_bot(&w);
    custom(w.send(&[early], &[&bot.key]).await, LOCKED);
    w.forward(7 * DAY).await;
    let (sol_a, sol_bot) = (w.sol(a.key.pubkey()).await, w.sol(bot.key.pubkey()).await);
    let due = by_bot(&w);
    w.send(&[due], &[&bot.key]).await.unwrap();
    assert_eq!((w.tokens(a.stake).await, w.tokens(a.reward).await), (100 * ONE, 15 * ONE));
    assert_eq!((w.tokens(bot.stake).await, w.tokens(bot.reward).await), (1, 0));
    assert!(w.sol(a.key.pubkey()).await > sol_a, "the staker gets the account rent back");
    assert_eq!(w.sol(bot.key.pubkey()).await, sol_bot);
}

#[tokio::test]
async fn owner_actions_need_the_owner() {
    let (mut w, admin) = World::ready(false, 100 * ONE).await;
    let x = w.user(ONE).await;
    custom(w.admin(&x, ix::SetAccess { access: Access::Open }).await, NOT_AUTHORITY);
    custom(w.admin(&x, ix::SetOffer { price: 1, terms: TERMS }).await, NOT_AUTHORITY);
    custom(w.withdraw(&x, 1).await, NOT_AUTHORITY);
    custom(w.admin(&admin, ix::SetOffer { price: 0, terms: TERMS }).await, BAD_OFFER);
    custom(w.admin(&admin, ix::SetOffer { price: 1, terms: [Term { seconds: 1, bps: 1 }; 3] }).await, BAD_OFFER);
    assert!(w.init(&admin, SAME, TERMS).await.is_err(), "a pool cannot be created twice");

    // Handover needs both sides, and payouts keep working afterwards.
    let accept = |w: &World| acc::AcceptAuthority { new_authority: x.key.pubkey(), pool: w.pool };
    let a = accept(&w);
    custom(w.send(&[mk(a, ix::AcceptAuthority {})], &[&x.key]).await, NOT_AUTHORITY);
    w.admin(&admin, ix::ProposeAuthority { new_authority: Some(x.key.pubkey()) }).await.unwrap();
    let a = accept(&w);
    w.send(&[mk(a, ix::AcceptAuthority {})], &[&x.key]).await.unwrap();
    custom(w.withdraw(&admin, 1).await, NOT_AUTHORITY);
    w.stake(&x, 0, ONE, 2).await.unwrap();
    w.forward(30 * DAY).await;
    w.unstake(&x, 0).await.unwrap();
    assert_eq!(w.tokens(x.stake).await, 1_350_000);
}

#[tokio::test]
async fn unsafe_tokens_are_refused() {
    for kind in [Kind::Fee, Kind::Freeze, Kind::Delegate] {
        let mut w = World::start().await;
        let good = w.coin(Kind::Good).await;
        let bad = w.coin(kind).await;
        let key = w.ctx.payer.insecure_clone();
        let admin = User { key, stake: Pubkey::default(), reward: Pubkey::default() };
        for (s, r) in [(bad, good), (good, bad)] {
            (w.stake, w.reward) = (s, r);
            custom(w.init(&admin, SAME, TERMS).await, BAD_MINT);
        }
    }
}

#[tokio::test]
async fn dust_and_unknown_terms_are_refused_and_positions_are_recorded() {
    let (mut w, admin) = World::ready(false, 100 * ONE).await;
    w.open(&admin).await;
    let u = w.user(100 * ONE).await;
    custom(w.stake(&u, 0, 0, 0).await, TOO_SMALL);
    custom(w.stake(&u, 0, 1, 0).await, TOO_SMALL);
    custom(w.stake_with(&u, 0, ONE, 3, 7 * DAY, 0).await, CHANGED);
    w.stake(&u, 0, 10 * ONE, 1).await.unwrap();
    let k = w.position(&u.key.pubkey(), 0);
    let a = w.ctx.banks_client.get_account(k).await.unwrap().unwrap();
    let p = Position::try_deserialize(&mut a.data.as_slice()).unwrap();
    assert_eq!((p.amount, p.reward, p.unlock_at - p.staked_at), (10 * ONE, 2_500_000, 14 * DAY));
}

#[test]
fn reward_maths() {
    assert_eq!(reward_for(1_000, SAME, 1500).unwrap(), 150);
    assert_eq!(reward_for(1, SAME, 1500).unwrap(), 0);
    assert!(reward_for(u64::MAX, u64::MAX, 10_000).is_err());
}
