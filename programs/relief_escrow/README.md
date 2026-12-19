# relief_escrow

Anchor 1.1.2 program implementing `contracts/ESCROW_SPEC.md` and ADR-012.

| Instruction | Signer | Effect |
|---|---|---|
| `initialize_config(allowed_mint)` | program upgrade authority | One-time: stores the allowed demo mint (6 decimals) in the `[b"config"]` PDA. No update or close. |
| `create_case(case_ref_hash, supplier, target_amount, expires_at)` | NGO authority | Creates `CaseEscrow` at `[b"case", case_ref_hash]` and its vault ATA owned by that PDA. |
| `fund_case(amount)` | donor | `amount` must equal the target and `now < expires_at`; `transfer_checked` into the vault. |
| `release_funds(evidence_hash)` | recorded authority | `now <= expires_at`, non-zero evidence hash; full vault to the supplier's token account (owner must be the stored supplier). Prepend `CreateIdempotent` for the supplier ATA in the same transaction. |
| `refund_expired()` | recorded donor | `now > expires_at`; full vault back to the donor's own token account. |

There is no admin withdraw, and the mint and supplier can't change after creation. Events carry only the case hash, public keys, mint, base-unit amounts, timestamps and the evidence hash.

## Tests

```bash
cargo test -p relief_escrow
```

The tests run the program in-process with `solana-program-test` (no Solana CLI needed) against the real SPL Token and Associated Token programs, and cover every case in ESCROW_SPEC §6 plus config, expiry boundaries, zero evidence hash and wrong vault. Because the program is loaded as a builtin in tests, they stand in the `ProgramData` account that the upgradeable loader owns on Devnet.

## Build and deploy

`anchor build` / `anchor deploy` need the Agave 3.1.10 toolchain (see `docs/ENV_SETUP.md`). Run `anchor keys sync` first: the program ID in `lib.rs` and `Anchor.toml` is a placeholder.
