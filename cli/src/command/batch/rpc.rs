use clap::Args;
use dialoguer::Confirm;
use eyre::{ensure, eyre, Result};
use solana_sdk::{
    commitment_config::CommitmentConfig,
    compute_budget::ComputeBudgetInstruction,
    hash::hash,
    instruction::Instruction,
    message::{v0::Message, VersionedMessage},
    pubkey::Pubkey,
    signature::Signature,
    signer::Signer,
    transaction::VersionedTransaction,
};
use squads_multisig::{
    anchor_lang::AccountDeserialize,
    pda::{get_multisig_pda, get_vault_pda},
    solana_rpc_client::nonblocking::rpc_client::RpcClient,
    squads_multisig_program::{self as program, state::VaultBatchTransaction},
    state::{Batch, Multisig, Permission, Proposal},
};

use super::plan::{compare_message, Plan};
use crate::utils::{create_signer_from_path, send_and_confirm_transaction};

#[derive(Args)]
pub struct Network {
    /// Solana RPC endpoint; its genesis must match the plan
    #[arg(long, default_value = "https://api.mainnet-beta.solana.com")]
    rpc_url: String,
}

impl Network {
    pub async fn connect(&self, plan: &Plan) -> Result<RpcClient> {
        let client =
            RpcClient::new_with_commitment(self.rpc_url.clone(), CommitmentConfig::confirmed());
        ensure!(
            client.get_genesis_hash().await? == plan.genesis_hash,
            "RPC genesis differs from the plan"
        );
        Ok(client)
    }
}

#[derive(Args)]
pub struct Signing {
    /// Signer file or Ledger URI, for example usb://ledger?key=60851
    #[arg(long)]
    keypair: String,
    /// Priority price in micro-lamports per compute unit
    #[arg(long, default_value_t = 5000)]
    compute_unit_price: u64,
    /// Outer transaction compute budget
    #[arg(long, default_value_t = 1_400_000)]
    compute_unit_limit: u32,
}

impl Signing {
    pub fn signer(&self) -> Result<Box<dyn Signer>> {
        create_signer_from_path(self.keypair.clone()).map_err(|error| eyre!(error.to_string()))
    }

    pub async fn submit(
        &self,
        client: &RpcClient,
        signer: &dyn Signer,
        instructions: Vec<Instruction>,
        description: &str,
    ) -> Result<()> {
        let mut all = vec![
            ComputeBudgetInstruction::set_compute_unit_limit(self.compute_unit_limit),
            ComputeBudgetInstruction::set_compute_unit_price(self.compute_unit_price),
        ];
        all.extend(instructions);
        let message = VersionedMessage::V0(Message::try_compile(
            &signer.pubkey(),
            &all,
            &[],
            client.get_latest_blockhash().await?,
        )?);
        let unsigned = VersionedTransaction {
            signatures: vec![Signature::default()],
            message: message.clone(),
        };
        ensure!(
            bincode::serialize(&unsigned)?.len() <= 1232,
            "Transaction exceeds the Solana packet size"
        );
        let simulation = client.simulate_transaction(&unsigned).await?.value;
        if let Some(error) = simulation.err {
            for log in simulation.logs.unwrap_or_default() {
                eprintln!("{log}");
            }
            return Err(eyre!("Simulation failed: {error:?}"));
        }
        println!("{description}\nSigner and fee payer: {}\nMessage SHA-256 (base58): {}\nSimulation passed; compute units: {:?}", signer.pubkey(), hash(&message.serialize()), simulation.units_consumed);
        ensure!(
            Confirm::new()
                .with_prompt("Sign and submit this transaction?")
                .default(false)
                .interact()?,
            "Cancelled before signing"
        );
        let transaction = VersionedTransaction::try_new(message, &[signer])?;
        let signature = send_and_confirm_transaction(&transaction, client).await?;
        println!("Confirmed: {signature}");
        Ok(())
    }
}

pub async fn read_account<T: AccountDeserialize>(client: &RpcClient, address: Pubkey) -> Result<T> {
    let account = client.get_account(&address).await?;
    ensure!(
        !account.executable && account.owner == program::ID,
        "Wrong account owner at {address}"
    );
    Ok(T::try_deserialize(&mut account.data.as_slice())?)
}

pub async fn read_multisig(client: &RpcClient, plan: &Plan) -> Result<Multisig> {
    let multisig: Multisig = read_account(client, plan.multisig).await?;
    ensure!(
        get_multisig_pda(&multisig.create_key, None) == (plan.multisig, multisig.bump),
        "Wrong multisig derivation"
    );
    Ok(multisig)
}

pub fn require_permission(
    multisig: &Multisig,
    member: Pubkey,
    permission: Permission,
) -> Result<()> {
    ensure!(
        multisig.member_has_permission(member, permission),
        "Signer lacks the required multisig permission"
    );
    Ok(())
}

const READ_ATTEMPTS: u32 = 15;
const READ_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(2);

/// Retries verify_stored_once so a lagging RPC read right after a confirmed write does not abort the run.
pub async fn verify_stored(client: &RpcClient, plan: &Plan) -> Result<(Batch, Proposal)> {
    verify_stored_until(client, plan, |_| true, "verified batch").await
}

/// Reads and verifies the batch until `done` holds, retrying lagging or inconsistent reads.
pub async fn verify_stored_until(
    client: &RpcClient,
    plan: &Plan,
    done: impl Fn(&Batch) -> bool,
    expected: &str,
) -> Result<(Batch, Proposal)> {
    let mut attempt = 1;
    loop {
        match verify_stored_once(client, plan).await {
            Ok((batch, proposal)) if done(&batch) => return Ok((batch, proposal)),
            Ok(_) if attempt >= READ_ATTEMPTS => {
                return Err(eyre!(
                    "RPC did not show the {expected} after {READ_ATTEMPTS} reads"
                ))
            }
            Err(error) if attempt >= READ_ATTEMPTS => return Err(error),
            Ok(_) => eprintln!("RPC does not show the {expected} yet; reading again"),
            Err(error) => eprintln!("Read attempt {attempt} failed ({error}); reading again"),
        }
        attempt += 1;
        std::thread::sleep(READ_RETRY_DELAY);
    }
}

async fn verify_stored_once(client: &RpcClient, plan: &Plan) -> Result<(Batch, Proposal)> {
    let batch: Batch = read_account(client, plan.batch_address().0).await?;
    let proposal: Proposal = read_account(client, plan.proposal_address().0).await?;
    ensure!(
        batch.multisig == plan.multisig && proposal.multisig == plan.multisig,
        "Wrong multisig"
    );
    ensure!(
        batch.index == plan.index && proposal.transaction_index == plan.index,
        "Wrong batch index"
    );
    ensure!(
        batch.bump == plan.batch_address().1 && proposal.bump == plan.proposal_address().1,
        "Wrong account bump"
    );
    ensure!(
        batch.creator == plan.member
            && batch.vault_index == plan.vault_index
            && batch.vault_bump == get_vault_pda(&plan.multisig, plan.vault_index, None).1,
        "Wrong creator or vault"
    );
    ensure!(
        batch.size as usize <= plan.messages.len()
            && batch.executed_transaction_index <= batch.size,
        "Unexpected batch size or execution index"
    );
    // Executed batch transactions are cleared by the program's take() call.
    for index in batch.executed_transaction_index + 1..=batch.size {
        let (address, bump) = plan.transaction_address(index);
        let stored: VaultBatchTransaction = read_account(client, address).await?;
        ensure!(
            stored.bump == bump && stored.ephemeral_signer_bumps.is_empty(),
            "Wrong transaction bump or additional signers"
        );
        compare_message(&stored.message, &plan.messages[index as usize - 1])?;
    }
    let current: Batch = read_account(client, plan.batch_address().0).await?;
    let current_proposal: Proposal = read_account(client, plan.proposal_address().0).await?;
    ensure!(
        current.size == batch.size
            && current.executed_transaction_index == batch.executed_transaction_index
            && current_proposal.status == proposal.status,
        "Batch or proposal changed during review; retry"
    );
    println!(
        "Stored transactions match plan: {} remaining, {} executed, {} planned. Status: {:?}",
        batch.size - batch.executed_transaction_index,
        batch.executed_transaction_index,
        plan.messages.len(),
        proposal.status
    );
    Ok((batch, proposal))
}
