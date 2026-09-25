use std::{collections::HashSet, fs, path::Path, str::FromStr};

use eyre::{ensure, Result};
use serde::Deserialize;
use solana_sdk::{
    bs58,
    hash::{hash, Hash},
    message::Message,
    pubkey::Pubkey,
    sanitize::Sanitize,
};
use squads_multisig::{
    anchor_lang::AnchorSerialize,
    pda::{get_proposal_pda, get_transaction_pda, get_vault_pda},
    squads_multisig_program::{self as program, CompiledInstruction, TransactionMessage},
    state::VaultTransactionMessage,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PlanFile {
    version: u8,
    genesis_hash: String,
    squad: Squad,
    member: String,
    batch_index: String,
    messages: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Squad {
    multisig: String,
    vault: String,
    vault_index: u8,
}

pub struct Plan {
    pub genesis_hash: Hash,
    pub multisig: Pubkey,
    pub vault: Pubkey,
    pub vault_index: u8,
    pub member: Pubkey,
    pub index: u64,
    pub messages: Vec<TransactionMessage>,
    pub file_hash: Hash,
}

impl Plan {
    pub fn read(path: &Path) -> Result<Self> {
        Self::parse(&fs::read(path)?)
    }

    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let file: PlanFile = serde_json::from_slice(bytes)?;
        ensure!(file.version == 1, "Unsupported plan version");
        let multisig = Pubkey::from_str(&file.squad.multisig)?;
        let vault = Pubkey::from_str(&file.squad.vault)?;
        ensure!(
            get_vault_pda(&multisig, file.squad.vault_index, None).0 == vault,
            "Plan vault derivation mismatch"
        );
        let index = file.batch_index.parse::<u64>()?;
        ensure!(index > 0, "Batch index must be positive");
        ensure!(!file.messages.is_empty(), "Empty batch");
        u32::try_from(file.messages.len())?;
        let messages = file
            .messages
            .iter()
            .map(|encoded| decode_message(encoded, vault))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            genesis_hash: Hash::from_str(&file.genesis_hash)?,
            multisig,
            vault,
            vault_index: file.squad.vault_index,
            member: Pubkey::from_str(&file.member)?,
            index,
            messages,
            file_hash: hash(bytes),
        })
    }

    pub fn batch_address(&self) -> (Pubkey, u8) {
        get_transaction_pda(&self.multisig, self.index, None)
    }

    pub fn proposal_address(&self) -> (Pubkey, u8) {
        get_proposal_pda(&self.multisig, self.index, None)
    }

    pub fn transaction_address(&self, index: u32) -> (Pubkey, u8) {
        Pubkey::find_program_address(
            &[
                program::SEED_PREFIX,
                self.multisig.as_ref(),
                program::SEED_TRANSACTION,
                &self.index.to_le_bytes(),
                program::SEED_BATCH_TRANSACTION,
                &index.to_le_bytes(),
            ],
            &program::ID,
        )
    }

    pub fn print(&self) -> Result<()> {
        let file_hash = self
            .file_hash
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        println!("Plan SHA-256 (hex): {file_hash}");
        println!("Genesis: {}\nMultisig: {}\nVault: {}\nCreator: {}\nBatch index: {}\nBatch: {}\nProposal: {}\nTransactions: {}",
            self.genesis_hash, self.multisig, self.vault, self.member, self.index,
            self.batch_address().0, self.proposal_address().0, self.messages.len());
        for (index, message) in self.messages.iter().enumerate() {
            let message: VaultTransactionMessage = message.clone().try_into()?;
            println!(
                "Transaction {} (stored message hash {}):",
                index + 1,
                hash(&message.try_to_vec()?)
            );
            for instruction in &message.instructions {
                println!(
                    "  Program: {}  Data (base58): {}",
                    message.account_keys[usize::from(instruction.program_id_index)],
                    bs58::encode(&instruction.data).into_string()
                );
                for position in &instruction.account_indexes {
                    let position = usize::from(*position);
                    println!(
                        "    {} signer={} writable={}",
                        message.account_keys[position],
                        message.is_signer_index(position),
                        message.is_static_writable_index(position)
                    );
                }
            }
        }
        Ok(())
    }
}

fn decode_message(encoded: &str, vault: Pubkey) -> Result<TransactionMessage> {
    let bytes = bs58::decode(encoded).into_vec()?;
    let message: Message = bincode::deserialize(&bytes)?;
    message.sanitize()?;
    ensure!(message.serialize() == bytes, "Noncanonical legacy message");
    ensure!(
        message.recent_blockhash == Hash::default(),
        "Plan messages must use the default blockhash"
    );
    ensure!(
        message.header.num_required_signatures == 1
            && message.header.num_readonly_signed_accounts == 0
            && message.account_keys[0] == vault,
        "The writable vault must be the only inner signer"
    );
    ensure!(!message.instructions.is_empty(), "Empty transaction");
    ensure!(
        message.account_keys.iter().collect::<HashSet<_>>().len() == message.account_keys.len(),
        "Duplicate message accounts"
    );
    let count = u8::try_from(message.account_keys.len())?;
    u8::try_from(message.instructions.len())?;
    for instruction in &message.instructions {
        u8::try_from(instruction.accounts.len())?;
        u16::try_from(instruction.data.len())?;
    }
    Ok(TransactionMessage {
        num_signers: 1,
        num_writable_signers: 1,
        num_writable_non_signers: count - 1 - message.header.num_readonly_unsigned_accounts,
        account_keys: message.account_keys.into(),
        instructions: message
            .instructions
            .into_iter()
            .map(|instruction| CompiledInstruction {
                program_id_index: instruction.program_id_index,
                account_indexes: instruction.accounts.into(),
                data: instruction.data.into(),
            })
            .collect::<Vec<_>>()
            .into(),
        address_table_lookups: Vec::new().into(),
    })
}

pub fn compare_message(
    stored: &VaultTransactionMessage,
    expected: &TransactionMessage,
) -> Result<()> {
    let expected: VaultTransactionMessage = expected.clone().try_into()?;
    ensure!(
        stored.try_to_vec()? == expected.try_to_vec()?,
        "Stored transaction differs from the plan"
    );
    Ok(())
}
