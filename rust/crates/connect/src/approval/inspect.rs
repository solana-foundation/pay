//! What a transaction does, read from its bytes.
//!
//! A wallet's owner is asked to sign a payment pay-connect built. Before
//! they are, and again before their signature is used, the transaction is
//! read here and refused unless it is nothing but that payment: transfers
//! of tokens out of the wallet's own token accounts, and the few
//! instructions that go with one. The connect.pay.sh page reads the same
//! bytes with its own decoder and shows what *it* found; this is the
//! server's half of that pair, and neither trusts the other's summary.
//!
//! The rules are an allowlist. An instruction that is not explicitly known
//! here refuses the whole transaction.

use std::str::FromStr;

use serde::{Deserialize, Serialize};
use solana_message::VersionedMessage;
use solana_message::compiled_instruction::CompiledInstruction;
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;

/// Most instructions a payment carries: two compute-budget settings, a
/// memo, and a create-account plus a transfer for each of a few recipients.
const INSTRUCTIONS_MAX: usize = 16;
/// Most transfers in one payment: the payee and its fee splits.
const PAYMENTS_MAX: usize = 8;

const COMPUTE_BUDGET_PROGRAM: Pubkey =
    Pubkey::from_str_const("ComputeBudget111111111111111111111111111111");
const MEMO_PROGRAM: Pubkey = Pubkey::from_str_const("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr");
const TOKEN_PROGRAM: Pubkey = Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
const TOKEN_2022_PROGRAM: Pubkey =
    Pubkey::from_str_const("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
const ASSOCIATED_TOKEN_PROGRAM: Pubkey =
    Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");

/// Compute Budget `SetComputeUnitLimit` (tag, `u32`) and
/// `SetComputeUnitPrice` (tag, `u64`): the two a payment sets, once each.
const COMPUTE_UNIT_LIMIT: (u8, usize) = (2, 1 + 4);
const COMPUTE_UNIT_PRICE: (u8, usize) = (3, 1 + 8);
/// SPL Token and Token-2022 `TransferChecked`: tag, `u64` amount, `u8` decimals.
const TRANSFER_CHECKED_TAG: u8 = 12;
const TRANSFER_CHECKED_LEN: usize = 1 + 8 + 1;
/// `TransferChecked` accounts: source, mint, destination, authority. More
/// would be multisig signers, which a wallet's own account never has.
const TRANSFER_CHECKED_ACCOUNTS: usize = 4;
/// Associated Token Account `Create` (empty data or tag 0) and
/// `CreateIdempotent` (tag 1). Accounts: funder, account, owner, mint,
/// system program, token program.
const ATA_CREATE_TAGS: [u8; 2] = [0, 1];
const ATA_CREATE_ACCOUNTS: usize = 6;

/// One transfer of tokens out of the wallet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Payment {
    /// The token's mint, base58.
    pub mint: String,
    /// The wallet's token account the tokens leave, base58.
    pub source: String,
    /// The token account they arrive in, base58.
    pub destination: String,
    /// Raw token units.
    pub amount: u64,
    pub decimals: u8,
}

/// A transaction that is nothing but a payment from one wallet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inspected {
    pub payments: Vec<Payment>,
    /// The wallet's position among the transaction's signatures.
    pub signer_index: usize,
}

/// Why a transaction is not put in front of a wallet's owner.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("the transaction is not a legacy or version 0 transaction")]
    Version,
    #[error("the transaction loads accounts from an address table, which cannot be shown")]
    AddressTable,
    #[error("the transaction's signature slots do not match its header")]
    Malformed,
    #[error("the wallet is not a signer of the transaction")]
    NotASigner,
    #[error("the wallet would pay the network fee; this wallet only pays through a sponsored fee")]
    WalletPaysFee,
    #[error("the transaction could change the wallet account itself")]
    WalletWritable,
    #[error("the transaction is already signed by someone else")]
    AlreadySigned,
    #[error("the transaction has {0} instructions, more than a payment needs")]
    TooManyInstructions(usize),
    #[error("the transaction calls {0}, which a payment does not use")]
    UnknownProgram(Pubkey),
    #[error("the transaction contains an instruction that is not a plain payment: {0}")]
    Instruction(&'static str),
    #[error("the transaction moves nothing out of the wallet")]
    NoPayment,
    #[error("the transaction makes {0} transfers, more than a payment needs")]
    TooManyPayments(usize),
}

/// Read `tx` as a payment from `wallet`, or refuse it.
///
/// Accepted: a compute-unit limit and price (once each), one memo naming no
/// account, creation of an associated token account funded by someone other
/// than the wallet, and `TransferChecked` out of the wallet's own associated
/// token account with the wallet as authority. The wallet must be a
/// read-only required signer, must not be the fee payer, and no other
/// signer may have signed yet (the recent blockhash is replaced before
/// signing, which would void their signature).
///
/// The page's decoder (`apps/connect/src/lib/transaction.ts`) applies the
/// same rules to the same bytes. Where the two differ this one is the
/// stricter, so nothing reaches the page that it would refuse.
pub fn inspect(tx: &VersionedTransaction, wallet: &Pubkey) -> Result<Inspected, Refusal> {
    let keys = static_keys(&tx.message)?;
    let required = usize::from(tx.message.header().num_required_signatures);
    if tx.signatures.len() != required || required > keys.len() {
        return Err(Refusal::Malformed);
    }
    let signer_index = keys
        .iter()
        .position(|key| key == wallet)
        .filter(|index| *index < required)
        .ok_or(Refusal::NotASigner)?;
    if signer_index == 0 {
        return Err(Refusal::WalletPaysFee);
    }
    // Nothing a payment does needs to write to the wallet account. Signers
    // come first in the keys, the read-only ones last among them.
    let read_only_signers = usize::from(tx.message.header().num_readonly_signed_accounts);
    let writable_signers = required.saturating_sub(read_only_signers);
    if signer_index < writable_signers {
        return Err(Refusal::WalletWritable);
    }
    if tx.signatures.iter().any(|s| *s != Signature::default()) {
        return Err(Refusal::AlreadySigned);
    }
    let instructions = tx.message.instructions();
    if instructions.len() > INSTRUCTIONS_MAX {
        return Err(Refusal::TooManyInstructions(instructions.len()));
    }
    let mut payments = Vec::new();
    let mut seen = Seen::default();
    for instruction in instructions {
        if let Some(payment) = inspect_instruction(instruction, keys, wallet, &mut seen)? {
            payments.push(payment);
        }
    }
    if payments.is_empty() {
        return Err(Refusal::NoPayment);
    }
    if payments.len() > PAYMENTS_MAX {
        return Err(Refusal::TooManyPayments(payments.len()));
    }
    Ok(Inspected {
        payments,
        signer_index,
    })
}

/// The transaction's account keys, all of them: a transaction that loads
/// more from an address table is refused, because those cannot be read
/// from its bytes.
fn static_keys(message: &VersionedMessage) -> Result<&[Pubkey], Refusal> {
    match message {
        VersionedMessage::Legacy(message) => Ok(&message.account_keys),
        VersionedMessage::V0(message) => {
            if message.address_table_lookups.is_empty() {
                Ok(&message.account_keys)
            } else {
                Err(Refusal::AddressTable)
            }
        }
        _ => Err(Refusal::Version),
    }
}

/// The instructions a payment carries at most once.
#[derive(Default)]
struct Seen {
    unit_limit: bool,
    unit_price: bool,
    memo: bool,
}

/// Mark `flag` seen, refusing a second occurrence.
fn once(flag: &mut bool, twice: &'static str) -> Result<(), Refusal> {
    if std::mem::replace(flag, true) {
        return Err(Refusal::Instruction(twice));
    }
    Ok(())
}

/// The payment an instruction makes, `None` for one that moves nothing, or
/// a refusal.
fn inspect_instruction(
    instruction: &CompiledInstruction,
    keys: &[Pubkey],
    wallet: &Pubkey,
    seen: &mut Seen,
) -> Result<Option<Payment>, Refusal> {
    let program = key_at(keys, instruction.program_id_index)?;
    if *program == COMPUTE_BUDGET_PROGRAM {
        inspect_compute_budget(instruction, seen)?;
        return Ok(None);
    }
    if *program == MEMO_PROGRAM {
        // A memo that names accounts asks them to sign it; a payment's
        // memo is only text.
        if !instruction.accounts.is_empty() {
            return Err(Refusal::Instruction("a memo that names accounts"));
        }
        once(&mut seen.memo, "more than one memo")?;
        return Ok(None);
    }
    if *program == ASSOCIATED_TOKEN_PROGRAM {
        inspect_account_creation(instruction, keys, wallet)?;
        return Ok(None);
    }
    if *program == TOKEN_PROGRAM || *program == TOKEN_2022_PROGRAM {
        return inspect_transfer(instruction, keys, wallet, program).map(Some);
    }
    Err(Refusal::UnknownProgram(*program))
}

/// A compute-unit limit or price, each at most once. Any other
/// compute-budget instruction is not one a payment sets.
fn inspect_compute_budget(
    instruction: &CompiledInstruction,
    seen: &mut Seen,
) -> Result<(), Refusal> {
    // It reads no account, so it can touch none.
    if !instruction.accounts.is_empty() {
        return Err(Refusal::Instruction(
            "a compute-budget instruction names accounts",
        ));
    }
    let shape = (instruction.data.first().copied(), instruction.data.len());
    if shape == (Some(COMPUTE_UNIT_LIMIT.0), COMPUTE_UNIT_LIMIT.1) {
        return once(&mut seen.unit_limit, "the compute-unit limit is set twice");
    }
    if shape == (Some(COMPUTE_UNIT_PRICE.0), COMPUTE_UNIT_PRICE.1) {
        return once(&mut seen.unit_price, "the compute-unit price is set twice");
    }
    Err(Refusal::Instruction(
        "a compute-budget instruction other than a unit limit or price",
    ))
}

/// Creating a token account for a recipient is part of paying them, as long
/// as the wallet is not the one paying the account's rent.
fn inspect_account_creation(
    instruction: &CompiledInstruction,
    keys: &[Pubkey],
    wallet: &Pubkey,
) -> Result<(), Refusal> {
    let is_create = match instruction.data.as_slice() {
        [] => true,
        [tag] => ATA_CREATE_TAGS.contains(tag),
        _ => false,
    };
    if !is_create {
        return Err(Refusal::Instruction(
            "an associated-token instruction other than creating an account",
        ));
    }
    if instruction.accounts.len() != ATA_CREATE_ACCOUNTS {
        return Err(Refusal::Instruction(
            "an account creation with unexpected accounts",
        ));
    }
    if key_at(keys, instruction.accounts[0])? == wallet {
        return Err(Refusal::Instruction(
            "the wallet would pay for creating a token account",
        ));
    }
    Ok(())
}

/// A `TransferChecked` signed by the wallet, out of the wallet's own
/// associated token account for the mint.
fn inspect_transfer(
    instruction: &CompiledInstruction,
    keys: &[Pubkey],
    wallet: &Pubkey,
    token_program: &Pubkey,
) -> Result<Payment, Refusal> {
    let data = instruction.data.as_slice();
    if data.len() != TRANSFER_CHECKED_LEN || data[0] != TRANSFER_CHECKED_TAG {
        return Err(Refusal::Instruction(
            "a token instruction other than a checked transfer",
        ));
    }
    if instruction.accounts.len() != TRANSFER_CHECKED_ACCOUNTS {
        return Err(Refusal::Instruction("a transfer with unexpected accounts"));
    }
    let source = key_at(keys, instruction.accounts[0])?;
    let mint = key_at(keys, instruction.accounts[1])?;
    let destination = key_at(keys, instruction.accounts[2])?;
    let authority = key_at(keys, instruction.accounts[3])?;
    if authority != wallet {
        return Err(Refusal::Instruction(
            "a transfer authorized by someone other than the wallet",
        ));
    }
    if *source != associated_token_address(wallet, mint, token_program) {
        return Err(Refusal::Instruction(
            "a transfer out of an account that is not the wallet's own for that token",
        ));
    }
    if source == destination {
        return Err(Refusal::Instruction(
            "a transfer back into the same account",
        ));
    }
    let amount = u64::from_le_bytes(
        data[1..9]
            .try_into()
            .expect("the length was checked: eight bytes of amount"),
    );
    if amount == 0 {
        return Err(Refusal::Instruction("a transfer of nothing"));
    }
    Ok(Payment {
        mint: mint.to_string(),
        source: source.to_string(),
        destination: destination.to_string(),
        amount,
        decimals: data[9],
    })
}

fn key_at(keys: &[Pubkey], index: u8) -> Result<&Pubkey, Refusal> {
    keys.get(usize::from(index)).ok_or(Refusal::Instruction(
        "an instruction names an account that is not there",
    ))
}

/// The address of `owner`'s associated token account for `mint`.
pub fn associated_token_address(owner: &Pubkey, mint: &Pubkey, token_program: &Pubkey) -> Pubkey {
    let seeds = &[owner.as_ref(), token_program.as_ref(), mint.as_ref()];
    Pubkey::find_program_address(seeds, &ASSOCIATED_TOKEN_PROGRAM).0
}

/// Parse a base58 address.
pub fn parse_address(value: &str) -> Option<Pubkey> {
    Pubkey::from_str(value).ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use solana_message::{AccountMeta, Instruction, Message, v0};

    pub(crate) const USDC: Pubkey =
        Pubkey::from_str_const("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v");
    const SYSTEM_PROGRAM: Pubkey = Pubkey::from_str_const("11111111111111111111111111111111");

    pub(crate) fn transfer(
        wallet: &Pubkey,
        recipient: &Pubkey,
        amount: u64,
        token_program: &Pubkey,
    ) -> Instruction {
        let mut data = vec![TRANSFER_CHECKED_TAG];
        data.extend_from_slice(&amount.to_le_bytes());
        data.push(6);
        Instruction {
            program_id: *token_program,
            accounts: vec![
                AccountMeta::new(
                    associated_token_address(wallet, &USDC, token_program),
                    false,
                ),
                AccountMeta::new_readonly(USDC, false),
                AccountMeta::new(
                    associated_token_address(recipient, &USDC, token_program),
                    false,
                ),
                AccountMeta::new_readonly(*wallet, true),
            ],
            data,
        }
    }

    fn budget() -> Instruction {
        Instruction {
            program_id: COMPUTE_BUDGET_PROGRAM,
            accounts: vec![],
            // SetComputeUnitLimit(200_000).
            data: vec![2, 0x40, 0x0d, 0x03, 0x00],
        }
    }

    fn memo(text: &str) -> Instruction {
        Instruction {
            program_id: MEMO_PROGRAM,
            accounts: vec![],
            data: text.as_bytes().to_vec(),
        }
    }

    fn create_account(funder: &Pubkey, owner: &Pubkey, tag: Option<u8>) -> Instruction {
        Instruction {
            program_id: ASSOCIATED_TOKEN_PROGRAM,
            accounts: vec![
                AccountMeta::new(*funder, true),
                AccountMeta::new(
                    associated_token_address(owner, &USDC, &TOKEN_PROGRAM),
                    false,
                ),
                AccountMeta::new_readonly(*owner, false),
                AccountMeta::new_readonly(USDC, false),
                AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
                AccountMeta::new_readonly(TOKEN_PROGRAM, false),
            ],
            data: tag.map(|tag| vec![tag]).unwrap_or_default(),
        }
    }

    /// An unsigned legacy transaction paid for by `fee_payer`.
    pub(crate) fn unsigned(
        fee_payer: &Pubkey,
        instructions: &[Instruction],
    ) -> VersionedTransaction {
        let message = Message::new(instructions, Some(fee_payer));
        let signatures =
            vec![Signature::default(); usize::from(message.header.num_required_signatures)];
        VersionedTransaction {
            signatures,
            message: VersionedMessage::Legacy(message),
        }
    }

    fn unsigned_v0(fee_payer: &Pubkey, instructions: &[Instruction]) -> VersionedTransaction {
        let message =
            v0::Message::try_compile(fee_payer, instructions, &[], Default::default()).unwrap();
        let signatures =
            vec![Signature::default(); usize::from(message.header.num_required_signatures)];
        VersionedTransaction {
            signatures,
            message: VersionedMessage::V0(message),
        }
    }

    struct Parties {
        wallet: Pubkey,
        sponsor: Pubkey,
        payee: Pubkey,
    }

    fn parties() -> Parties {
        Parties {
            wallet: Pubkey::new_unique(),
            sponsor: Pubkey::new_unique(),
            payee: Pubkey::new_unique(),
        }
    }

    #[test]
    fn a_sponsored_payment_is_read_exactly() {
        let p = parties();
        for build in [unsigned, unsigned_v0] {
            let tx = build(
                &p.sponsor,
                &[
                    budget(),
                    create_account(&p.sponsor, &p.payee, Some(1)),
                    transfer(&p.wallet, &p.payee, 50_000, &TOKEN_PROGRAM),
                    memo("order 42"),
                ],
            );
            let inspected = inspect(&tx, &p.wallet).expect("a plain payment");
            assert_eq!(
                inspected.payments,
                vec![Payment {
                    mint: USDC.to_string(),
                    source: associated_token_address(&p.wallet, &USDC, &TOKEN_PROGRAM).to_string(),
                    destination: associated_token_address(&p.payee, &USDC, &TOKEN_PROGRAM)
                        .to_string(),
                    amount: 50_000,
                    decimals: 6,
                }]
            );
            let keys = tx.message.static_account_keys();
            assert_eq!(keys[inspected.signer_index], p.wallet);
            assert_ne!(inspected.signer_index, 0, "the sponsor pays the fee");
        }
    }

    #[test]
    fn splits_and_token_2022_are_payments_too() {
        let p = parties();
        let fee_recipient = Pubkey::new_unique();
        let tx = unsigned(
            &p.sponsor,
            &[
                transfer(&p.wallet, &p.payee, 900, &TOKEN_2022_PROGRAM),
                transfer(&p.wallet, &fee_recipient, 100, &TOKEN_2022_PROGRAM),
            ],
        );
        let inspected = inspect(&tx, &p.wallet).unwrap();
        assert_eq!(
            inspected
                .payments
                .iter()
                .map(|p| p.amount)
                .collect::<Vec<_>>(),
            vec![900, 100]
        );
    }

    /// Everything a compromised builder could add to drain or take over the
    /// wallet, each refused.
    #[test]
    fn anything_but_a_plain_payment_is_refused() {
        let p = parties();
        let pay = || transfer(&p.wallet, &p.payee, 50_000, &TOKEN_PROGRAM);
        let token = |tag: u8, extra: usize| {
            let mut ix = pay();
            ix.data[0] = tag;
            ix.data.truncate(TRANSFER_CHECKED_LEN - extra);
            ix
        };
        let system_transfer = Instruction {
            program_id: SYSTEM_PROGRAM,
            accounts: vec![
                AccountMeta::new(p.wallet, true),
                AccountMeta::new(p.payee, false),
            ],
            data: vec![2, 0, 0, 0, 0x40, 0x42, 0x0f, 0, 0, 0, 0, 0],
        };
        let other_authority = {
            let mut ix = pay();
            ix.accounts[3] = AccountMeta::new_readonly(p.sponsor, true);
            // The wallet must still sign something for the case to reach
            // the authority check rather than `NotASigner`.
            ix.accounts.push(AccountMeta::new_readonly(p.wallet, true));
            ix
        };
        let foreign_source = {
            let mut ix = pay();
            ix.accounts[0] = AccountMeta::new(Pubkey::new_unique(), false);
            ix
        };
        let to_itself = {
            let mut ix = pay();
            ix.accounts[2] = ix.accounts[0].clone();
            ix
        };
        let budget_with_account = {
            let mut ix = budget();
            ix.accounts.push(AccountMeta::new(p.wallet, true));
            ix
        };
        let cases: Vec<(&str, Vec<Instruction>)> = vec![
            ("a system transfer of SOL", vec![pay(), system_transfer]),
            (
                "an unknown program",
                vec![
                    pay(),
                    Instruction {
                        program_id: Pubkey::new_unique(),
                        accounts: vec![AccountMeta::new(p.wallet, true)],
                        data: vec![],
                    },
                ],
            ),
            ("Approve (a delegate)", vec![pay(), token(4, 1)]),
            ("SetAuthority", vec![pay(), token(6, 0)]),
            ("CloseAccount", vec![pay(), token(9, 9)]),
            ("plain Transfer", vec![token(3, 1)]),
            ("TransferCheckedWithFee", vec![token(26, 0)]),
            (
                "a transfer with trailing data",
                vec![{
                    let mut ix = pay();
                    ix.data.push(0);
                    ix
                }],
            ),
            ("a transfer another key authorizes", vec![other_authority]),
            (
                "a transfer from an account that is not the wallet's",
                vec![foreign_source],
            ),
            ("a transfer to itself", vec![to_itself]),
            (
                "a transfer of zero",
                vec![transfer(&p.wallet, &p.payee, 0, &TOKEN_PROGRAM)],
            ),
            (
                "the wallet funding an account",
                vec![create_account(&p.wallet, &p.payee, Some(1)), pay()],
            ),
            (
                "an associated-token instruction that is not a create",
                vec![create_account(&p.sponsor, &p.payee, Some(2)), pay()],
            ),
            (
                "a compute-budget instruction naming an account",
                vec![budget_with_account, pay()],
            ),
            ("no payment at all", vec![budget(), memo("nothing")]),
            ("two memos", vec![pay(), memo("one"), memo("two")]),
            (
                "a memo the wallet signs",
                vec![pay(), {
                    let mut ix = memo("signed");
                    ix.accounts.push(AccountMeta::new_readonly(p.wallet, true));
                    ix
                }],
            ),
            (
                "the compute-unit limit set twice",
                vec![budget(), budget(), pay()],
            ),
            (
                "a compute-budget instruction that is not a limit or price",
                vec![
                    Instruction {
                        program_id: COMPUTE_BUDGET_PROGRAM,
                        accounts: vec![],
                        // RequestHeapFrame.
                        data: vec![1, 0, 0, 4, 0],
                    },
                    pay(),
                ],
            ),
            (
                "too many transfers",
                (0..=PAYMENTS_MAX).map(|_| pay()).collect(),
            ),
            ("too many instructions", {
                let mut all: Vec<Instruction> = (0..INSTRUCTIONS_MAX)
                    .map(|_| create_account(&p.sponsor, &p.payee, Some(1)))
                    .collect();
                all.push(pay());
                all
            }),
        ];
        for (what, instructions) in cases {
            let tx = unsigned(&p.sponsor, &instructions);
            assert!(inspect(&tx, &p.wallet).is_err(), "{what} must be refused");
        }
    }

    /// Each rule fires for its own reason, not because another happened to.
    #[test]
    fn refusals_name_the_rule_that_was_broken() {
        let p = parties();
        let pay = || transfer(&p.wallet, &p.payee, 50_000, &TOKEN_PROGRAM);
        let refusal = |instructions: &[Instruction]| {
            inspect(&unsigned(&p.sponsor, instructions), &p.wallet).unwrap_err()
        };
        let writable_wallet = {
            let mut ix = pay();
            ix.accounts[3] = AccountMeta::new(p.wallet, true);
            ix
        };
        assert_eq!(refusal(&[writable_wallet]), Refusal::WalletWritable);
        assert_eq!(
            refusal(&[pay(), memo("one"), memo("two")]),
            Refusal::Instruction("more than one memo")
        );
        assert_eq!(
            refusal(&[budget(), budget(), pay()]),
            Refusal::Instruction("the compute-unit limit is set twice")
        );
        let unknown = Pubkey::new_unique();
        assert_eq!(
            refusal(&[
                pay(),
                Instruction {
                    program_id: unknown,
                    accounts: vec![],
                    data: vec![],
                }
            ]),
            Refusal::UnknownProgram(unknown)
        );
        let mut approve = pay();
        approve.data[0] = 4;
        assert_eq!(
            refusal(&[approve]),
            Refusal::Instruction("a token instruction other than a checked transfer")
        );
        let mut foreign_source = pay();
        foreign_source.accounts[0] = AccountMeta::new(Pubkey::new_unique(), false);
        assert_eq!(
            refusal(&[foreign_source]),
            Refusal::Instruction(
                "a transfer out of an account that is not the wallet's own for that token"
            )
        );
        assert_eq!(
            refusal(&[create_account(&p.wallet, &p.payee, Some(1)), pay()]),
            // The wallet funds the account, which also makes it writable:
            // that is caught first.
            Refusal::WalletWritable
        );
        // A price and a limit together, once each, are a normal payment.
        let price = Instruction {
            program_id: COMPUTE_BUDGET_PROGRAM,
            accounts: vec![],
            data: vec![3, 1, 0, 0, 0, 0, 0, 0, 0],
        };
        assert!(inspect(&unsigned(&p.sponsor, &[budget(), price, pay()]), &p.wallet).is_ok());
    }

    #[test]
    fn the_wallet_must_sign_and_must_not_pay_the_fee() {
        let p = parties();
        let pay = transfer(&p.wallet, &p.payee, 50_000, &TOKEN_PROGRAM);
        assert_eq!(
            inspect(&unsigned(&p.wallet, std::slice::from_ref(&pay)), &p.wallet),
            Err(Refusal::WalletPaysFee)
        );
        // Someone else's payment: the wallet is not in it.
        let stranger = Pubkey::new_unique();
        assert_eq!(
            inspect(&unsigned(&p.sponsor, std::slice::from_ref(&pay)), &stranger),
            Err(Refusal::NotASigner)
        );
        // Present, but only as a recipient's owner: not a signer.
        let tx = unsigned(
            &p.sponsor,
            &[
                create_account(&p.sponsor, &stranger, Some(1)),
                transfer(&p.wallet, &p.payee, 1, &TOKEN_PROGRAM),
            ],
        );
        assert_eq!(inspect(&tx, &stranger), Err(Refusal::NotASigner));
    }

    #[test]
    fn a_transaction_someone_already_signed_or_with_an_address_table_is_refused() {
        let p = parties();
        let pay = transfer(&p.wallet, &p.payee, 50_000, &TOKEN_PROGRAM);
        let mut signed = unsigned(&p.sponsor, std::slice::from_ref(&pay));
        signed.signatures[0] = Signature::from([7_u8; 64]);
        assert_eq!(inspect(&signed, &p.wallet), Err(Refusal::AlreadySigned));

        let mut short = unsigned(&p.sponsor, std::slice::from_ref(&pay));
        short.signatures.pop();
        assert_eq!(inspect(&short, &p.wallet), Err(Refusal::Malformed));

        let mut with_table = unsigned_v0(&p.sponsor, &[pay]);
        if let VersionedMessage::V0(message) = &mut with_table.message {
            message
                .address_table_lookups
                .push(v0::MessageAddressTableLookup {
                    account_key: Pubkey::new_unique(),
                    writable_indexes: vec![0],
                    readonly_indexes: vec![],
                });
        }
        assert_eq!(inspect(&with_table, &p.wallet), Err(Refusal::AddressTable));
    }
}
