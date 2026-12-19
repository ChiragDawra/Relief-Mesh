//! ReliefMesh case escrow (see `contracts/ESCROW_SPEC.md`, ADR-012).
//!
//! One `CaseEscrow` PDA per opaque 32-byte case hash holds exactly one
//! demo-token allocation in an associated token account owned by the PDA.
//! The recorded donor funds the exact target, only the recorded NGO
//! authority can release it to the supplier fixed at creation, and only
//! the recorded donor can take it back after expiry. There is no admin
//! withdraw, no update and no close instruction.
//!
//! No personal data is stored or emitted: only the case hash, public keys,
//! the mint, base-unit amounts, timestamps, status and the evidence hash.

use anchor_lang::prelude::*;
use anchor_lang::solana_program::bpf_loader_upgradeable;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token::{self, Mint, Token, TokenAccount, TransferChecked};

declare_id!("Fm16TZkm48r82AvkE771XCcqdkhvAYi6ty5TAMxv7C6k");

/// Demo mint decimals (ADR-012).
pub const MINT_DECIMALS: u8 = 6;
pub const CASE_SEED: &[u8] = b"case";
pub const CONFIG_SEED: &[u8] = b"config";

#[program]
pub mod relief_escrow {
    use super::*;

    /// One-time setup of the allowed demo mint. Only the program's upgrade
    /// authority can call it, and the config can never be changed or closed.
    pub fn initialize_config(ctx: Context<InitializeConfig>, allowed_mint: Pubkey) -> Result<()> {
        let authority = upgrade_authority(&ctx.accounts.program_data)?;
        require_keys_eq!(authority, ctx.accounts.payer.key(), EscrowError::NotUpgradeAuthority);
        require_keys_eq!(allowed_mint, ctx.accounts.mint.key(), EscrowError::WrongMint);
        require!(
            ctx.accounts.mint.decimals == MINT_DECIMALS,
            EscrowError::WrongMintDecimals
        );

        let config = &mut ctx.accounts.config;
        config.allowed_mint = allowed_mint;
        config.bump = ctx.bumps.config;
        Ok(())
    }

    /// NGO authority creates the escrow for an approved case.
    pub fn create_case(
        ctx: Context<CreateCase>,
        case_ref_hash: [u8; 32],
        supplier: Pubkey,
        target_amount: u64,
        expires_at: i64,
    ) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        require!(case_ref_hash != [0u8; 32], EscrowError::ZeroCaseHash);
        require!(target_amount > 0, EscrowError::ZeroAmount);
        require!(expires_at > now, EscrowError::ExpiryNotInFuture);
        require_keys_neq!(supplier, Pubkey::default(), EscrowError::InvalidSupplier);

        let escrow = &mut ctx.accounts.case_escrow;
        escrow.case_ref_hash = case_ref_hash;
        escrow.authority = ctx.accounts.authority.key();
        escrow.supplier = supplier;
        escrow.mint = ctx.accounts.mint.key();
        escrow.donor = Pubkey::default();
        escrow.target_amount = target_amount;
        escrow.funded_amount = 0;
        escrow.expires_at = expires_at;
        escrow.status = EscrowStatus::Created;
        escrow.evidence_hash = [0u8; 32];
        escrow.bump = ctx.bumps.case_escrow;

        emit!(CaseCreated {
            case_ref_hash,
            authority: escrow.authority,
            supplier,
            mint: escrow.mint,
            amount: target_amount,
            expires_at,
            timestamp: now,
        });
        Ok(())
    }

    /// Donor funds the exact target amount from their own token account.
    pub fn fund_case(ctx: Context<FundCase>, amount: u64) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        let escrow = &ctx.accounts.case_escrow;
        require!(escrow.status == EscrowStatus::Created, EscrowError::InvalidStatus);
        require!(now < escrow.expires_at, EscrowError::Expired);
        require!(amount > 0, EscrowError::ZeroAmount);
        require!(amount == escrow.target_amount, EscrowError::AmountMismatch);

        token::transfer_checked(
            CpiContext::new(
                ctx.accounts.token_program.key(),
                TransferChecked {
                    from: ctx.accounts.donor_token_account.to_account_info(),
                    mint: ctx.accounts.mint.to_account_info(),
                    to: ctx.accounts.vault.to_account_info(),
                    authority: ctx.accounts.donor.to_account_info(),
                },
            ),
            amount,
            MINT_DECIMALS,
        )?;

        let escrow = &mut ctx.accounts.case_escrow;
        escrow.donor = ctx.accounts.donor.key();
        escrow.funded_amount = amount;
        escrow.status = EscrowStatus::Funded;

        emit!(CaseFunded {
            case_ref_hash: escrow.case_ref_hash,
            donor: escrow.donor,
            mint: escrow.mint,
            amount,
            timestamp: now,
        });
        Ok(())
    }

    /// Recorded NGO authority releases the full escrow to the fixed supplier
    /// after a human verified delivery. Release is allowed up to and
    /// including `expires_at`.
    pub fn release_funds(ctx: Context<ReleaseFunds>, evidence_hash: [u8; 32]) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        let escrow = &ctx.accounts.case_escrow;
        require!(escrow.status == EscrowStatus::Funded, EscrowError::InvalidStatus);
        require!(now <= escrow.expires_at, EscrowError::Expired);
        require!(evidence_hash != [0u8; 32], EscrowError::ZeroEvidenceHash);
        require!(
            ctx.accounts.vault.amount == escrow.funded_amount,
            EscrowError::VaultBalanceMismatch
        );

        let amount = escrow.funded_amount;
        let case_ref_hash = escrow.case_ref_hash;
        let bump = escrow.bump;
        let signer_seeds: &[&[&[u8]]] = &[&[CASE_SEED, case_ref_hash.as_ref(), &[bump]]];

        token::transfer_checked(
            CpiContext::new(
                ctx.accounts.token_program.key(),
                TransferChecked {
                    from: ctx.accounts.vault.to_account_info(),
                    mint: ctx.accounts.mint.to_account_info(),
                    to: ctx.accounts.supplier_token_account.to_account_info(),
                    authority: ctx.accounts.case_escrow.to_account_info(),
                },
            )
            .with_signer(signer_seeds),
            amount,
            MINT_DECIMALS,
        )?;

        let escrow = &mut ctx.accounts.case_escrow;
        escrow.evidence_hash = evidence_hash;
        escrow.status = EscrowStatus::Released;

        emit!(FundsReleased {
            case_ref_hash,
            authority: escrow.authority,
            supplier: escrow.supplier,
            mint: escrow.mint,
            amount,
            evidence_hash,
            timestamp: now,
        });
        Ok(())
    }

    /// Recorded donor takes the funds back after expiry if they were never
    /// released.
    pub fn refund_expired(ctx: Context<RefundExpired>) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        let escrow = &ctx.accounts.case_escrow;
        require!(escrow.status == EscrowStatus::Funded, EscrowError::InvalidStatus);
        require!(now > escrow.expires_at, EscrowError::NotExpired);
        require!(
            ctx.accounts.vault.amount == escrow.funded_amount,
            EscrowError::VaultBalanceMismatch
        );

        let amount = escrow.funded_amount;
        let case_ref_hash = escrow.case_ref_hash;
        let bump = escrow.bump;
        let signer_seeds: &[&[&[u8]]] = &[&[CASE_SEED, case_ref_hash.as_ref(), &[bump]]];

        token::transfer_checked(
            CpiContext::new(
                ctx.accounts.token_program.key(),
                TransferChecked {
                    from: ctx.accounts.vault.to_account_info(),
                    mint: ctx.accounts.mint.to_account_info(),
                    to: ctx.accounts.donor_token_account.to_account_info(),
                    authority: ctx.accounts.case_escrow.to_account_info(),
                },
            )
            .with_signer(signer_seeds),
            amount,
            MINT_DECIMALS,
        )?;

        let escrow = &mut ctx.accounts.case_escrow;
        escrow.status = EscrowStatus::Refunded;

        emit!(FundsRefunded {
            case_ref_hash,
            donor: escrow.donor,
            mint: escrow.mint,
            amount,
            timestamp: now,
        });
        Ok(())
    }
}

/// Reads the upgrade authority from this program's ProgramData account.
/// The account must sit at the address the upgradeable loader derives for
/// this program and be owned by that loader, so it cannot be faked.
fn upgrade_authority(program_data: &UncheckedAccount) -> Result<Pubkey> {
    let (expected, _) = Pubkey::find_program_address(&[crate::ID.as_ref()], &bpf_loader_upgradeable::id());
    require_keys_eq!(program_data.key(), expected, EscrowError::NotUpgradeAuthority);
    require_keys_eq!(
        *program_data.owner,
        bpf_loader_upgradeable::id(),
        EscrowError::NotUpgradeAuthority
    );

    // UpgradeableLoaderState::ProgramData layout (bincode):
    // u32 tag (= 3) | u64 slot | u8 option tag | [u8; 32] authority
    let data = program_data.try_borrow_data()?;
    require!(data.len() >= 45, EscrowError::NotUpgradeAuthority);
    let tag = u32::from_le_bytes(data[0..4].try_into().unwrap());
    require!(tag == 3, EscrowError::NotUpgradeAuthority);
    require!(data[12] == 1, EscrowError::NotUpgradeAuthority);
    Ok(Pubkey::new_from_array(data[13..45].try_into().unwrap()))
}

// ── Accounts ──────────────────────────────────────────────────────────

#[account]
#[derive(InitSpace)]
pub struct Config {
    pub allowed_mint: Pubkey,
    pub bump: u8,
}

#[account]
#[derive(InitSpace)]
pub struct CaseEscrow {
    pub case_ref_hash: [u8; 32],
    pub authority: Pubkey,
    pub supplier: Pubkey,
    pub mint: Pubkey,
    pub donor: Pubkey,
    pub target_amount: u64,
    pub funded_amount: u64,
    pub expires_at: i64,
    pub status: EscrowStatus,
    pub evidence_hash: [u8; 32],
    pub bump: u8,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, PartialEq, Eq, Debug, InitSpace)]
pub enum EscrowStatus {
    Created,
    Funded,
    Released,
    Refunded,
}

#[derive(Accounts)]
pub struct InitializeConfig<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(init, payer = payer, space = 8 + Config::INIT_SPACE, seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    pub mint: Account<'info, Mint>,
    /// CHECK: verified in `upgrade_authority` (derived address + loader owner).
    pub program_data: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
#[instruction(case_ref_hash: [u8; 32])]
pub struct CreateCase<'info> {
    #[account(mut)]
    pub authority: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Account<'info, Config>,
    #[account(
        init,
        payer = authority,
        space = 8 + CaseEscrow::INIT_SPACE,
        seeds = [CASE_SEED, case_ref_hash.as_ref()],
        bump,
    )]
    pub case_escrow: Account<'info, CaseEscrow>,
    #[account(
        constraint = mint.key() == config.allowed_mint @ EscrowError::WrongMint,
        constraint = mint.decimals == MINT_DECIMALS @ EscrowError::WrongMintDecimals,
    )]
    pub mint: Account<'info, Mint>,
    #[account(
        init,
        payer = authority,
        associated_token::mint = mint,
        associated_token::authority = case_escrow,
        associated_token::token_program = token_program,
    )]
    pub vault: Account<'info, TokenAccount>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct FundCase<'info> {
    pub donor: Signer<'info>,
    #[account(
        mut,
        seeds = [CASE_SEED, case_escrow.case_ref_hash.as_ref()],
        bump = case_escrow.bump,
        has_one = mint @ EscrowError::WrongMint,
    )]
    pub case_escrow: Account<'info, CaseEscrow>,
    pub mint: Account<'info, Mint>,
    #[account(
        mut,
        constraint = donor_token_account.owner == donor.key() @ EscrowError::WrongTokenOwner,
        constraint = donor_token_account.mint == mint.key() @ EscrowError::WrongMint,
    )]
    pub donor_token_account: Account<'info, TokenAccount>,
    #[account(
        mut,
        associated_token::mint = mint,
        associated_token::authority = case_escrow,
        associated_token::token_program = token_program,
    )]
    pub vault: Account<'info, TokenAccount>,
    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct ReleaseFunds<'info> {
    pub authority: Signer<'info>,
    #[account(
        mut,
        seeds = [CASE_SEED, case_escrow.case_ref_hash.as_ref()],
        bump = case_escrow.bump,
        has_one = authority @ EscrowError::Unauthorized,
        has_one = mint @ EscrowError::WrongMint,
    )]
    pub case_escrow: Account<'info, CaseEscrow>,
    pub mint: Account<'info, Mint>,
    #[account(
        mut,
        associated_token::mint = mint,
        associated_token::authority = case_escrow,
        associated_token::token_program = token_program,
    )]
    pub vault: Account<'info, TokenAccount>,
    #[account(
        mut,
        constraint = supplier_token_account.owner == case_escrow.supplier @ EscrowError::WrongSupplierAccount,
        constraint = supplier_token_account.mint == mint.key() @ EscrowError::WrongMint,
    )]
    pub supplier_token_account: Account<'info, TokenAccount>,
    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct RefundExpired<'info> {
    pub donor: Signer<'info>,
    #[account(
        mut,
        seeds = [CASE_SEED, case_escrow.case_ref_hash.as_ref()],
        bump = case_escrow.bump,
        has_one = donor @ EscrowError::Unauthorized,
        has_one = mint @ EscrowError::WrongMint,
    )]
    pub case_escrow: Account<'info, CaseEscrow>,
    pub mint: Account<'info, Mint>,
    #[account(
        mut,
        associated_token::mint = mint,
        associated_token::authority = case_escrow,
        associated_token::token_program = token_program,
    )]
    pub vault: Account<'info, TokenAccount>,
    #[account(
        mut,
        constraint = donor_token_account.owner == case_escrow.donor @ EscrowError::WrongTokenOwner,
        constraint = donor_token_account.mint == mint.key() @ EscrowError::WrongMint,
    )]
    pub donor_token_account: Account<'info, TokenAccount>,
    pub token_program: Program<'info, Token>,
}

// ── Events (no personal data) ─────────────────────────────────────────

#[event]
pub struct CaseCreated {
    pub case_ref_hash: [u8; 32],
    pub authority: Pubkey,
    pub supplier: Pubkey,
    pub mint: Pubkey,
    pub amount: u64,
    pub expires_at: i64,
    pub timestamp: i64,
}

#[event]
pub struct CaseFunded {
    pub case_ref_hash: [u8; 32],
    pub donor: Pubkey,
    pub mint: Pubkey,
    pub amount: u64,
    pub timestamp: i64,
}

#[event]
pub struct FundsReleased {
    pub case_ref_hash: [u8; 32],
    pub authority: Pubkey,
    pub supplier: Pubkey,
    pub mint: Pubkey,
    pub amount: u64,
    pub evidence_hash: [u8; 32],
    pub timestamp: i64,
}

#[event]
pub struct FundsRefunded {
    pub case_ref_hash: [u8; 32],
    pub donor: Pubkey,
    pub mint: Pubkey,
    pub amount: u64,
    pub timestamp: i64,
}

// ── Errors ────────────────────────────────────────────────────────────

#[error_code]
pub enum EscrowError {
    #[msg("Target amount must be greater than zero")]
    ZeroAmount,
    #[msg("Case hash must not be all zeros")]
    ZeroCaseHash,
    #[msg("Expiry must be in the future")]
    ExpiryNotInFuture,
    #[msg("Supplier wallet is not valid")]
    InvalidSupplier,
    #[msg("Mint is not the allowed demo mint")]
    WrongMint,
    #[msg("Mint must have 6 decimals")]
    WrongMintDecimals,
    #[msg("Escrow is not in the required status")]
    InvalidStatus,
    #[msg("Escrow has expired")]
    Expired,
    #[msg("Escrow has not expired yet")]
    NotExpired,
    #[msg("Amount must equal the escrow target")]
    AmountMismatch,
    #[msg("Token account is not owned by the expected wallet")]
    WrongTokenOwner,
    #[msg("Destination is not the supplier's token account")]
    WrongSupplierAccount,
    #[msg("Signer is not allowed to perform this action")]
    Unauthorized,
    #[msg("Evidence hash must not be all zeros")]
    ZeroEvidenceHash,
    #[msg("Vault balance does not match the funded amount")]
    VaultBalanceMismatch,
    #[msg("Signer is not the program upgrade authority")]
    NotUpgradeAuthority,
}
