//! Native tests for the relief_escrow program (contracts/ESCROW_SPEC.md §6).
//!
//! The program runs in-process through solana-program-test's builtin
//! processor, while the real SPL Token and Associated Token programs run as
//! bundled SBF binaries, so every CPI and account check is exercised.

// solana-program-test 3.x marks its API as "unstable" (deprecation warnings only).
#![allow(deprecated)]

use anchor_lang::{AccountDeserialize, InstructionData, ToAccountMetas};
use relief_escrow::{accounts as ix_accounts, instruction as ix, CaseEscrow, EscrowError, EscrowStatus};
use solana_program_test::{processor, BanksClientError, ProgramTest, ProgramTestContext};
use solana_sdk::{
    account::Account,
    account_info::AccountInfo,
    clock::Clock,
    entrypoint::ProgramResult,
    instruction::{Instruction, InstructionError},
    program_pack::Pack,
    pubkey::Pubkey,
    signature::{Keypair, Signer},
    transaction::{Transaction, TransactionError},
};
use spl_associated_token_account_interface::{address::get_associated_token_address, instruction as ata_ix};
use spl_token_interface::{instruction as token_ix, state as token_state};

const DECIMALS: u8 = 6;
const TARGET: u64 = 250_000_000; // 250 demo units
const BPF_LOADER_UPGRADEABLE: Pubkey = anchor_lang::solana_program::bpf_loader_upgradeable::ID;

fn process(program_id: &Pubkey, accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    // Anchor's entry ties every argument to one lifetime; the builtin runs
    // synchronously, so widening the lifetimes for the call is sound here.
    let program_id: &'static Pubkey = Box::leak(Box::new(*program_id));
    let accounts: &'static [AccountInfo<'static>] = unsafe { std::mem::transmute(accounts) };
    let data: &'static [u8] = Box::leak(data.to_vec().into_boxed_slice());
    relief_escrow::entry(program_id, accounts, data)
}

struct Env {
    ctx: ProgramTestContext,
    upgrade_authority: Keypair,
    mint: Pubkey,
    authority: Keypair,
    donor: Keypair,
    supplier: Keypair,
    now: i64,
}

fn program_data_address() -> Pubkey {
    Pubkey::find_program_address(&[relief_escrow::ID.as_ref()], &BPF_LOADER_UPGRADEABLE).0
}

fn case_pda(hash: &[u8; 32]) -> Pubkey {
    Pubkey::find_program_address(&[b"case", hash.as_ref()], &relief_escrow::ID).0
}

fn config_pda() -> Pubkey {
    Pubkey::find_program_address(&[b"config"], &relief_escrow::ID).0
}

fn custom(err: EscrowError) -> u32 {
    anchor_lang::error::ERROR_CODE_OFFSET + err as u32
}

fn error_code(result: Result<(), BanksClientError>) -> Option<u32> {
    match result {
        Err(BanksClientError::TransactionError(TransactionError::InstructionError(
            _,
            InstructionError::Custom(code),
        ))) => Some(code),
        Err(BanksClientError::SimulationError {
            err: TransactionError::InstructionError(_, InstructionError::Custom(code)),
            ..
        }) => Some(code),
        _ => None,
    }
}

fn expect_error(result: Result<(), BanksClientError>, err: EscrowError) {
    let code = error_code(result);
    assert_eq!(code, Some(custom(err)), "expected {:?}", err);
}

impl Env {
    async fn new() -> Self {
        let upgrade_authority = Keypair::new();
        let mut pt = ProgramTest::new("relief_escrow", relief_escrow::ID, processor!(process));

        // The program is loaded as a builtin here, so stand in the
        // ProgramData account the upgradeable loader would own on Devnet.
        let mut data = Vec::with_capacity(45);
        data.extend_from_slice(&3u32.to_le_bytes());
        data.extend_from_slice(&0u64.to_le_bytes());
        data.push(1);
        data.extend_from_slice(upgrade_authority.pubkey().as_ref());
        pt.add_account(
            program_data_address(),
            Account {
                lamports: 1_000_000_000,
                data,
                owner: BPF_LOADER_UPGRADEABLE,
                executable: false,
                rent_epoch: 0,
            },
        );
        let authority = Keypair::new();
        let donor = Keypair::new();
        let supplier = Keypair::new();
        for k in [&upgrade_authority, &authority, &donor, &supplier] {
            pt.add_account(
                k.pubkey(),
                Account {
                    lamports: 10_000_000_000,
                    ..Account::default()
                },
            );
        }

        let ctx = pt.start_with_context().await;
        let clock: Clock = ctx.banks_client.get_sysvar().await.unwrap();
        let mut env = Env {
            ctx,
            upgrade_authority,
            mint: Pubkey::default(),
            authority,
            donor,
            supplier,
            now: clock.unix_timestamp,
        };
        env.mint = env.create_mint(DECIMALS).await;
        env
    }

    async fn send(&mut self, ixs: &[Instruction], signers: &[&Keypair]) -> Result<(), BanksClientError> {
        let payer = signers[0];
        let blockhash = self.ctx.get_new_latest_blockhash().await.unwrap();
        self.ctx.last_blockhash = blockhash;
        let tx = Transaction::new_signed_with_payer(ixs, Some(&payer.pubkey()), signers, blockhash);
        self.ctx.banks_client.process_transaction(tx).await
    }

    async fn create_mint(&mut self, decimals: u8) -> Pubkey {
        let mint = Keypair::new();
        let rent = self.ctx.banks_client.get_rent().await.unwrap();
        let space = token_state::Mint::LEN;
        let auth = self.upgrade_authority.insecure_clone();
        self.send(
            &[
                solana_system_interface::instruction::create_account(
                    &auth.pubkey(),
                    &mint.pubkey(),
                    rent.minimum_balance(space),
                    space as u64,
                    &spl_token_interface::ID,
                ),
                token_ix::initialize_mint2(&spl_token_interface::ID, &mint.pubkey(), &auth.pubkey(), None, decimals)
                    .unwrap(),
            ],
            &[&auth, &mint],
        )
        .await
        .unwrap();
        mint.pubkey()
    }

    /// Creates `owner`'s ATA for `mint` and mints `amount` into it.
    async fn fund_wallet(&mut self, owner: &Pubkey, mint: &Pubkey, amount: u64) -> Pubkey {
        let auth = self.upgrade_authority.insecure_clone();
        let ata = get_associated_token_address(owner, mint);
        let mut ixs = vec![ata_ix::create_associated_token_account_idempotent(
            &auth.pubkey(),
            owner,
            mint,
            &spl_token_interface::ID,
        )];
        if amount > 0 {
            ixs.push(token_ix::mint_to(&spl_token_interface::ID, mint, &ata, &auth.pubkey(), &[], amount).unwrap());
        }
        self.send(&ixs, &[&auth]).await.unwrap();
        ata
    }

    async fn token_balance(&mut self, account: &Pubkey) -> u64 {
        let acc = self.ctx.banks_client.get_account(*account).await.unwrap().unwrap();
        token_state::Account::unpack(&acc.data).unwrap().amount
    }

    async fn escrow(&mut self, hash: &[u8; 32]) -> CaseEscrow {
        let acc = self
            .ctx
            .banks_client
            .get_account(case_pda(hash))
            .await
            .unwrap()
            .unwrap();
        CaseEscrow::try_deserialize(&mut acc.data.as_slice()).unwrap()
    }

    fn warp_to(&mut self, unix_timestamp: i64) {
        let clock = Clock {
            unix_timestamp,
            ..Clock::default()
        };
        self.ctx.set_sysvar(&clock);
    }

    async fn init_config(&mut self, signer: &Keypair, mint: Pubkey) -> Result<(), BanksClientError> {
        let ix = Instruction {
            program_id: relief_escrow::ID,
            accounts: ix_accounts::InitializeConfig {
                payer: signer.pubkey(),
                config: config_pda(),
                mint,
                program_data: program_data_address(),
                system_program: solana_system_interface::program::ID,
            }
            .to_account_metas(None),
            data: ix::InitializeConfig { allowed_mint: mint }.data(),
        };
        self.send(&[ix], &[signer]).await
    }

    fn create_case_ix(&self, hash: [u8; 32], mint: Pubkey, target: u64, expires_at: i64) -> Instruction {
        let pda = case_pda(&hash);
        Instruction {
            program_id: relief_escrow::ID,
            accounts: ix_accounts::CreateCase {
                authority: self.authority.pubkey(),
                config: config_pda(),
                case_escrow: pda,
                mint,
                vault: get_associated_token_address(&pda, &mint),
                token_program: spl_token_interface::ID,
                associated_token_program: spl_associated_token_account_interface::program::ID,
                system_program: solana_system_interface::program::ID,
            }
            .to_account_metas(None),
            data: ix::CreateCase {
                case_ref_hash: hash,
                supplier: self.supplier.pubkey(),
                target_amount: target,
                expires_at,
            }
            .data(),
        }
    }

    async fn create_case(&mut self, hash: [u8; 32], target: u64, expires_at: i64) -> Result<(), BanksClientError> {
        let ix = self.create_case_ix(hash, self.mint, target, expires_at);
        let authority = self.authority.insecure_clone();
        self.send(&[ix], &[&authority]).await
    }

    fn fund_ix(&self, hash: [u8; 32], donor: &Pubkey, source: Pubkey, amount: u64) -> Instruction {
        let pda = case_pda(&hash);
        Instruction {
            program_id: relief_escrow::ID,
            accounts: ix_accounts::FundCase {
                donor: *donor,
                case_escrow: pda,
                mint: self.mint,
                donor_token_account: source,
                vault: get_associated_token_address(&pda, &self.mint),
                token_program: spl_token_interface::ID,
            }
            .to_account_metas(None),
            data: ix::FundCase { amount }.data(),
        }
    }

    async fn fund(&mut self, hash: [u8; 32], amount: u64) -> Result<(), BanksClientError> {
        let donor = self.donor.insecure_clone();
        let source = get_associated_token_address(&donor.pubkey(), &self.mint);
        let ix = self.fund_ix(hash, &donor.pubkey(), source, amount);
        self.send(&[ix], &[&donor]).await
    }

    fn release_ix(
        &self,
        hash: [u8; 32],
        signer: &Pubkey,
        destination: Pubkey,
        vault: Option<Pubkey>,
        evidence: [u8; 32],
    ) -> Instruction {
        let pda = case_pda(&hash);
        Instruction {
            program_id: relief_escrow::ID,
            accounts: ix_accounts::ReleaseFunds {
                authority: *signer,
                case_escrow: pda,
                mint: self.mint,
                vault: vault.unwrap_or_else(|| get_associated_token_address(&pda, &self.mint)),
                supplier_token_account: destination,
                token_program: spl_token_interface::ID,
            }
            .to_account_metas(None),
            data: ix::ReleaseFunds {
                evidence_hash: evidence,
            }
            .data(),
        }
    }

    /// Release as the recorded authority to the supplier's ATA, created
    /// idempotently in the same transaction (ADR-012).
    async fn release(&mut self, hash: [u8; 32], evidence: [u8; 32]) -> Result<(), BanksClientError> {
        let authority = self.authority.insecure_clone();
        let supplier_ata = get_associated_token_address(&self.supplier.pubkey(), &self.mint);
        let create = ata_ix::create_associated_token_account_idempotent(
            &authority.pubkey(),
            &self.supplier.pubkey(),
            &self.mint,
            &spl_token_interface::ID,
        );
        let ix = self.release_ix(hash, &authority.pubkey(), supplier_ata, None, evidence);
        self.send(&[create, ix], &[&authority]).await
    }

    fn refund_ix(&self, hash: [u8; 32], signer: &Pubkey, destination: Pubkey) -> Instruction {
        let pda = case_pda(&hash);
        Instruction {
            program_id: relief_escrow::ID,
            accounts: ix_accounts::RefundExpired {
                donor: *signer,
                case_escrow: pda,
                mint: self.mint,
                vault: get_associated_token_address(&pda, &self.mint),
                donor_token_account: destination,
                token_program: spl_token_interface::ID,
            }
            .to_account_metas(None),
            data: ix::RefundExpired {}.data(),
        }
    }

    async fn refund(&mut self, hash: [u8; 32]) -> Result<(), BanksClientError> {
        let donor = self.donor.insecure_clone();
        let dest = get_associated_token_address(&donor.pubkey(), &self.mint);
        let ix = self.refund_ix(hash, &donor.pubkey(), dest);
        self.send(&[ix], &[&donor]).await
    }

    /// Config + one created case + donor wallet holding `donor_balance`.
    async fn ready(donor_balance: u64) -> (Self, [u8; 32]) {
        let mut env = Env::new().await;
        let ua = env.upgrade_authority.insecure_clone();
        env.init_config(&ua, env.mint).await.unwrap();
        let donor = env.donor.pubkey();
        let mint = env.mint;
        env.fund_wallet(&donor, &mint, donor_balance).await;
        let hash = [7u8; 32];
        env.create_case(hash, TARGET, env.now + 3600).await.unwrap();
        (env, hash)
    }
}

const EVIDENCE: [u8; 32] = [42u8; 32];

// ── Config ────────────────────────────────────────────────────────────

#[tokio::test]
async fn config_only_by_upgrade_authority_and_only_once() {
    let mut env = Env::new().await;
    let stranger = env.authority.insecure_clone();
    expect_error(
        env.init_config(&stranger, env.mint).await,
        EscrowError::NotUpgradeAuthority,
    );

    let ua = env.upgrade_authority.insecure_clone();
    env.init_config(&ua, env.mint).await.unwrap();
    // Second initialisation fails: the config PDA already exists.
    assert!(env.init_config(&ua, env.mint).await.is_err());
}

#[tokio::test]
async fn config_rejects_mint_with_wrong_decimals() {
    let mut env = Env::new().await;
    let nine = env.create_mint(9).await;
    let ua = env.upgrade_authority.insecure_clone();
    expect_error(env.init_config(&ua, nine).await, EscrowError::WrongMintDecimals);
}

// ── create_case ───────────────────────────────────────────────────────

#[tokio::test]
async fn creates_case_with_valid_args() {
    let (mut env, hash) = Env::ready(TARGET).await;
    let e = env.escrow(&hash).await;
    assert_eq!(e.status, EscrowStatus::Created);
    assert_eq!(e.authority, env.authority.pubkey());
    assert_eq!(e.supplier, env.supplier.pubkey());
    assert_eq!(e.mint, env.mint);
    assert_eq!(e.donor, Pubkey::default());
    assert_eq!(e.target_amount, TARGET);
    let vault = get_associated_token_address(&case_pda(&hash), &env.mint);
    assert_eq!(env.token_balance(&vault).await, 0);
}

#[tokio::test]
async fn rejects_zero_target() {
    let (mut env, _) = Env::ready(0).await;
    expect_error(
        env.create_case([1u8; 32], 0, env.now + 60).await,
        EscrowError::ZeroAmount,
    );
}

#[tokio::test]
async fn rejects_past_expiry() {
    let (mut env, _) = Env::ready(0).await;
    expect_error(
        env.create_case([1u8; 32], TARGET, env.now - 1).await,
        EscrowError::ExpiryNotInFuture,
    );
}

#[tokio::test]
async fn rejects_duplicate_case_hash() {
    let (mut env, hash) = Env::ready(0).await;
    assert!(env.create_case(hash, TARGET, env.now + 60).await.is_err());
}

#[tokio::test]
async fn rejects_wrong_mint() {
    let (mut env, _) = Env::ready(0).await;
    let other = env.create_mint(DECIMALS).await;
    let ix = env.create_case_ix([2u8; 32], other, TARGET, env.now + 60);
    let authority = env.authority.insecure_clone();
    expect_error(env.send(&[ix], &[&authority]).await, EscrowError::WrongMint);
}

// ── fund_case ─────────────────────────────────────────────────────────

#[tokio::test]
async fn funds_exact_amount() {
    let (mut env, hash) = Env::ready(TARGET).await;
    env.fund(hash, TARGET).await.unwrap();
    let e = env.escrow(&hash).await;
    assert_eq!(e.status, EscrowStatus::Funded);
    assert_eq!(e.donor, env.donor.pubkey());
    assert_eq!(e.funded_amount, TARGET);
    let vault = get_associated_token_address(&case_pda(&hash), &env.mint);
    assert_eq!(env.token_balance(&vault).await, TARGET);
}

#[tokio::test]
async fn rejects_under_and_over_funding() {
    let (mut env, hash) = Env::ready(TARGET * 2).await;
    expect_error(env.fund(hash, TARGET - 1).await, EscrowError::AmountMismatch);
    expect_error(env.fund(hash, TARGET + 1).await, EscrowError::AmountMismatch);
}

#[tokio::test]
async fn rejects_wrong_source_owner() {
    let (mut env, hash) = Env::ready(TARGET).await;
    // Donor signs but points at someone else's token account.
    let stranger = Keypair::new().pubkey();
    let mint = env.mint;
    let other_ata = env.fund_wallet(&stranger, &mint, TARGET).await;
    let donor = env.donor.insecure_clone();
    let ix = env.fund_ix(hash, &donor.pubkey(), other_ata, TARGET);
    expect_error(env.send(&[ix], &[&donor]).await, EscrowError::WrongTokenOwner);
}

#[tokio::test]
async fn rejects_funding_after_expiry() {
    let (mut env, hash) = Env::ready(TARGET).await;
    let expiry = env.escrow(&hash).await.expires_at;
    env.warp_to(expiry); // fund requires now < expires_at
    expect_error(env.fund(hash, TARGET).await, EscrowError::Expired);
}

#[tokio::test]
async fn rejects_funding_twice() {
    let (mut env, hash) = Env::ready(TARGET * 2).await;
    env.fund(hash, TARGET).await.unwrap();
    expect_error(env.fund(hash, TARGET).await, EscrowError::InvalidStatus);
}

// ── release_funds ─────────────────────────────────────────────────────

#[tokio::test]
async fn releases_once_and_records_evidence() {
    let (mut env, hash) = Env::ready(TARGET).await;
    env.fund(hash, TARGET).await.unwrap();
    env.release(hash, EVIDENCE).await.unwrap();

    let e = env.escrow(&hash).await;
    assert_eq!(e.status, EscrowStatus::Released);
    assert_eq!(e.evidence_hash, EVIDENCE);
    let supplier_ata = get_associated_token_address(&env.supplier.pubkey(), &env.mint);
    assert_eq!(env.token_balance(&supplier_ata).await, TARGET);
    let vault = get_associated_token_address(&case_pda(&hash), &env.mint);
    assert_eq!(env.token_balance(&vault).await, 0);

    expect_error(env.release(hash, EVIDENCE).await, EscrowError::InvalidStatus);
}

#[tokio::test]
async fn release_allowed_exactly_at_expiry() {
    let (mut env, hash) = Env::ready(TARGET).await;
    env.fund(hash, TARGET).await.unwrap();
    let expiry = env.escrow(&hash).await.expires_at;
    env.warp_to(expiry);
    env.release(hash, EVIDENCE).await.unwrap();
}

#[tokio::test]
async fn rejects_release_after_expiry() {
    let (mut env, hash) = Env::ready(TARGET).await;
    env.fund(hash, TARGET).await.unwrap();
    let expiry = env.escrow(&hash).await.expires_at;
    env.warp_to(expiry + 1);
    expect_error(env.release(hash, EVIDENCE).await, EscrowError::Expired);
}

#[tokio::test]
async fn rejects_release_by_non_authority() {
    let (mut env, hash) = Env::ready(TARGET).await;
    env.fund(hash, TARGET).await.unwrap();
    let imposter = env.donor.insecure_clone();
    let supplier = env.supplier.pubkey();
    let mint = env.mint;
    let supplier_ata = env.fund_wallet(&supplier, &mint, 0).await;
    let ix = env.release_ix(hash, &imposter.pubkey(), supplier_ata, None, EVIDENCE);
    expect_error(env.send(&[ix], &[&imposter]).await, EscrowError::Unauthorized);
}

#[tokio::test]
async fn rejects_release_before_funded() {
    let (mut env, hash) = Env::ready(TARGET).await;
    expect_error(env.release(hash, EVIDENCE).await, EscrowError::InvalidStatus);
}

#[tokio::test]
async fn rejects_supplier_destination_mismatch() {
    let (mut env, hash) = Env::ready(TARGET).await;
    env.fund(hash, TARGET).await.unwrap();
    let authority = env.authority.insecure_clone();
    let mint = env.mint;
    // Authority tries to send the escrow to its own token account.
    let own_ata = env.fund_wallet(&authority.pubkey(), &mint, 0).await;
    let ix = env.release_ix(hash, &authority.pubkey(), own_ata, None, EVIDENCE);
    expect_error(env.send(&[ix], &[&authority]).await, EscrowError::WrongSupplierAccount);
}

#[tokio::test]
async fn rejects_wrong_vault() {
    let (mut env, hash) = Env::ready(TARGET * 2).await;
    env.fund(hash, TARGET).await.unwrap();
    // A token account of the right mint but not the case PDA's vault.
    let donor_ata = get_associated_token_address(&env.donor.pubkey(), &env.mint);
    let supplier = env.supplier.pubkey();
    let mint = env.mint;
    let supplier_ata = env.fund_wallet(&supplier, &mint, 0).await;
    let authority = env.authority.insecure_clone();
    let ix = env.release_ix(hash, &authority.pubkey(), supplier_ata, Some(donor_ata), EVIDENCE);
    assert!(env.send(&[ix], &[&authority]).await.is_err());
    assert_eq!(env.escrow(&hash).await.status, EscrowStatus::Funded);
}

#[tokio::test]
async fn rejects_zero_evidence_hash() {
    let (mut env, hash) = Env::ready(TARGET).await;
    env.fund(hash, TARGET).await.unwrap();
    expect_error(env.release(hash, [0u8; 32]).await, EscrowError::ZeroEvidenceHash);
}

// ── refund_expired ────────────────────────────────────────────────────

#[tokio::test]
async fn refund_rejected_before_expiry() {
    let (mut env, hash) = Env::ready(TARGET).await;
    env.fund(hash, TARGET).await.unwrap();
    let expiry = env.escrow(&hash).await.expires_at;
    env.warp_to(expiry); // refund requires now > expires_at
    expect_error(env.refund(hash).await, EscrowError::NotExpired);
}

#[tokio::test]
async fn refund_rejected_for_wrong_donor() {
    let (mut env, hash) = Env::ready(TARGET).await;
    env.fund(hash, TARGET).await.unwrap();
    let expiry = env.escrow(&hash).await.expires_at;
    env.warp_to(expiry + 1);
    let imposter = env.authority.insecure_clone();
    let mint = env.mint;
    let dest = env.fund_wallet(&imposter.pubkey(), &mint, 0).await;
    let ix = env.refund_ix(hash, &imposter.pubkey(), dest);
    expect_error(env.send(&[ix], &[&imposter]).await, EscrowError::Unauthorized);
}

#[tokio::test]
async fn refund_after_expiry_once() {
    let (mut env, hash) = Env::ready(TARGET).await;
    env.fund(hash, TARGET).await.unwrap();
    let donor_ata = get_associated_token_address(&env.donor.pubkey(), &env.mint);
    assert_eq!(env.token_balance(&donor_ata).await, 0);
    let expiry = env.escrow(&hash).await.expires_at;
    env.warp_to(expiry + 1);
    env.refund(hash).await.unwrap();
    assert_eq!(env.token_balance(&donor_ata).await, TARGET);
    assert_eq!(env.escrow(&hash).await.status, EscrowStatus::Refunded);
    expect_error(env.refund(hash).await, EscrowError::InvalidStatus);
}

#[tokio::test]
async fn refund_cannot_follow_release() {
    let (mut env, hash) = Env::ready(TARGET).await;
    env.fund(hash, TARGET).await.unwrap();
    env.release(hash, EVIDENCE).await.unwrap();
    let expiry = env.escrow(&hash).await.expires_at;
    env.warp_to(expiry + 1);
    expect_error(env.refund(hash).await, EscrowError::InvalidStatus);
}
