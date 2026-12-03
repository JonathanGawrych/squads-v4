use std::path::PathBuf;

use clap::Args;
use eyre::{ensure, Result};
use solana_sdk::{
    instruction::{AccountMeta, Instruction},
    pubkey::Pubkey,
    system_program,
};
use squads_multisig::{
    anchor_lang::{AnchorSerialize, InstructionData, ToAccountMetas},
    squads_multisig_program::{
        self as program, accounts, instruction, BatchAddTransactionArgs, BatchCreateArgs,
        ProposalCreateArgs,
    },
    state::{Permission, ProposalStatus, VaultTransactionMessage},
};

use super::{
    plan::Plan,
    rpc::{
        read_multisig, require_permission, verify_stored, verify_stored_until, Network, Signing,
    },
};

/// Create a native Batch and its Draft proposal, without adding or activating transactions.
#[derive(Args)]
pub struct BatchCreate {
    #[arg(long)]
    plan: PathBuf,
    #[command(flatten)]
    network: Network,
    #[command(flatten)]
    signing: Signing,
}

/// Add the remaining plan transactions to an existing Draft batch, checking stored transactions first.
#[derive(Args)]
pub struct BatchAddTransactions {
    #[arg(long)]
    plan: PathBuf,
    #[command(flatten)]
    network: Network,
    #[command(flatten)]
    signing: Signing,
}

/// Show the local plan's programs, instruction bytes and account permissions. No RPC or signer required.
#[derive(Args)]
pub struct BatchReview {
    #[arg(long)]
    plan: PathBuf,
}

/// Compare every unexecuted on-chain batch transaction with the local plan. Read-only.
#[derive(Args)]
pub struct BatchVerify {
    #[arg(long)]
    plan: PathBuf,
    #[command(flatten)]
    network: Network,
}

/// Activate a fully stored, verified Draft batch for voting.
#[derive(Args)]
pub struct BatchActivate {
    #[arg(long)]
    plan: PathBuf,
    #[command(flatten)]
    network: Network,
    #[command(flatten)]
    signing: Signing,
}

/// Execute the remaining transactions of an Approved batch in order, checking the plan first.
#[derive(Args)]
pub struct BatchExecute {
    #[arg(long)]
    plan: PathBuf,
    #[command(flatten)]
    network: Network,
    #[command(flatten)]
    signing: Signing,
}

pub fn create_instructions(plan: &Plan) -> Vec<Instruction> {
    vec![
        Instruction {
            program_id: program::ID,
            accounts: accounts::BatchCreate {
                multisig: plan.multisig,
                batch: plan.batch_address().0,
                creator: plan.member,
                rent_payer: plan.member,
                system_program: system_program::ID,
            }
            .to_account_metas(None),
            data: instruction::BatchCreate {
                args: BatchCreateArgs {
                    vault_index: plan.vault_index,
                    memo: None,
                },
            }
            .data(),
        },
        Instruction {
            program_id: program::ID,
            accounts: accounts::ProposalCreate {
                multisig: plan.multisig,
                proposal: plan.proposal_address().0,
                creator: plan.member,
                rent_payer: plan.member,
                system_program: system_program::ID,
            }
            .to_account_metas(None),
            data: instruction::ProposalCreate {
                args: ProposalCreateArgs {
                    transaction_index: plan.index,
                    draft: true,
                },
            }
            .data(),
        },
    ]
}

pub fn add_instruction(plan: &Plan, index: u32) -> Result<Instruction> {
    ensure!(
        index > 0 && index as usize <= plan.messages.len(),
        "Transaction index outside the plan"
    );
    Ok(Instruction {
        program_id: program::ID,
        accounts: accounts::BatchAddTransaction {
            multisig: plan.multisig,
            proposal: plan.proposal_address().0,
            batch: plan.batch_address().0,
            transaction: plan.transaction_address(index).0,
            member: plan.member,
            rent_payer: plan.member,
            system_program: system_program::ID,
        }
        .to_account_metas(None),
        data: instruction::BatchAddTransaction {
            args: BatchAddTransactionArgs {
                ephemeral_signers: 0,
                transaction_message: plan.messages[index as usize - 1].try_to_vec()?,
            },
        }
        .data(),
    })
}

pub fn activate_instruction(plan: &Plan, member: Pubkey) -> Instruction {
    Instruction {
        program_id: program::ID,
        accounts: accounts::ProposalActivate {
            multisig: plan.multisig,
            proposal: plan.proposal_address().0,
            member,
        }
        .to_account_metas(None),
        data: instruction::ProposalActivate {}.data(),
    }
}

pub fn execute_instruction(plan: &Plan, member: Pubkey, index: u32) -> Result<Instruction> {
    ensure!(
        index > 0 && index as usize <= plan.messages.len(),
        "Transaction index outside the plan"
    );
    let message: VaultTransactionMessage = plan.messages[index as usize - 1].clone().try_into()?;
    let mut accounts = accounts::BatchExecuteTransaction {
        multisig: plan.multisig,
        member,
        proposal: plan.proposal_address().0,
        batch: plan.batch_address().0,
        transaction: plan.transaction_address(index).0,
    }
    .to_account_metas(None);
    accounts.extend(
        message
            .account_keys
            .iter()
            .enumerate()
            .map(|(index, address)| AccountMeta {
                pubkey: *address,
                is_signer: false,
                is_writable: message.is_static_writable_index(index),
            }),
    );
    Ok(Instruction {
        program_id: program::ID,
        accounts,
        data: instruction::BatchExecuteTransaction {}.data(),
    })
}

impl BatchCreate {
    pub async fn execute(self) -> Result<()> {
        let plan = Plan::read(&self.plan)?;
        plan.print()?;
        let client = self.network.connect(&plan).await?;
        let multisig = read_multisig(&client, &plan).await?;
        ensure!(
            multisig.transaction_index.checked_add(1) == Some(plan.index),
            "Plan index is not the next live multisig index; prepare and review a new plan"
        );
        let signer = self.signing.signer()?;
        ensure!(
            signer.pubkey() == plan.member,
            "Ledger/signer address differs from the plan creator"
        );
        require_permission(&multisig, signer.pubkey(), Permission::Initiate)?;
        self.signing
            .submit(
                &client,
                &*signer,
                create_instructions(&plan),
                "Create batch and Draft proposal",
            )
            .await?;
        let (batch, proposal) = verify_stored(&client, &plan).await?;
        ensure!(
            batch.size == 0 && matches!(proposal.status, ProposalStatus::Draft { .. }),
            "Unexpected state after batch creation"
        );
        Ok(())
    }
}

impl BatchAddTransactions {
    pub async fn execute(self) -> Result<()> {
        let plan = Plan::read(&self.plan)?;
        plan.print()?;
        let client = self.network.connect(&plan).await?;
        let signer = self.signing.signer()?;
        ensure!(
            signer.pubkey() == plan.member,
            "Only the plan creator can add transactions"
        );
        require_permission(
            &read_multisig(&client, &plan).await?,
            signer.pubkey(),
            Permission::Initiate,
        )?;
        loop {
            let (batch, proposal) = verify_stored(&client, &plan).await?;
            ensure!(
                matches!(proposal.status, ProposalStatus::Draft { .. })
                    && batch.executed_transaction_index == 0,
                "Batch must be Draft and unexecuted"
            );
            if batch.size as usize == plan.messages.len() {
                println!("All transactions are stored. Review before running batch-activate.");
                return Ok(());
            }
            let index = batch.size + 1;
            self.signing
                .submit(
                    &client,
                    &*signer,
                    vec![add_instruction(&plan, index)?],
                    &format!("Store transaction {index}/{}", plan.messages.len()),
                )
                .await?;
            verify_stored_until(
                &client,
                &plan,
                |after| after.size == index,
                "stored transaction",
            )
            .await?;
        }
    }
}

impl BatchReview {
    pub async fn execute(self) -> Result<()> {
        Plan::read(&self.plan)?.print()
    }
}

impl BatchVerify {
    pub async fn execute(self) -> Result<()> {
        let plan = Plan::read(&self.plan)?;
        plan.print()?;
        let client = self.network.connect(&plan).await?;
        read_multisig(&client, &plan).await?;
        let (batch, _) = verify_stored(&client, &plan).await?;
        ensure!(
            batch.size as usize == plan.messages.len(),
            "Batch does not yet contain the complete plan"
        );
        Ok(())
    }
}

impl BatchActivate {
    pub async fn execute(self) -> Result<()> {
        let plan = Plan::read(&self.plan)?;
        plan.print()?;
        let client = self.network.connect(&plan).await?;
        let (batch, proposal) = verify_stored(&client, &plan).await?;
        ensure!(
            batch.size as usize == plan.messages.len()
                && batch.executed_transaction_index == 0
                && matches!(proposal.status, ProposalStatus::Draft { .. }),
            "Activation requires the complete unexecuted Draft batch"
        );
        let signer = self.signing.signer()?;
        let multisig = read_multisig(&client, &plan).await?;
        ensure!(
            plan.index > multisig.stale_transaction_index,
            "Proposal is stale"
        );
        require_permission(&multisig, signer.pubkey(), Permission::Initiate)?;
        self.signing
            .submit(
                &client,
                &*signer,
                vec![activate_instruction(&plan, signer.pubkey())],
                "Activate batch for voting",
            )
            .await?;
        let (_, proposal) = verify_stored(&client, &plan).await?;
        ensure!(
            matches!(
                proposal.status,
                ProposalStatus::Active { .. } | ProposalStatus::Approved { .. }
            ),
            "Unexpected proposal status after activation"
        );
        Ok(())
    }
}

impl BatchExecute {
    pub async fn execute(self) -> Result<()> {
        let plan = Plan::read(&self.plan)?;
        plan.print()?;
        let client = self.network.connect(&plan).await?;
        let signer = self.signing.signer()?;
        require_permission(
            &read_multisig(&client, &plan).await?,
            signer.pubkey(),
            Permission::Execute,
        )?;
        loop {
            let (batch, proposal) = verify_stored(&client, &plan).await?;
            ensure!(
                batch.size as usize == plan.messages.len(),
                "Batch must contain the complete plan"
            );
            if batch.executed_transaction_index == batch.size {
                ensure!(
                    matches!(proposal.status, ProposalStatus::Executed { .. }),
                    "Unexpected completed proposal status"
                );
                println!("All batch transactions have executed.");
                return Ok(());
            }
            ensure!(
                matches!(proposal.status, ProposalStatus::Approved { .. }),
                "Batch is not Approved"
            );
            let index = batch.executed_transaction_index + 1;
            self.signing
                .submit(
                    &client,
                    &*signer,
                    vec![execute_instruction(&plan, signer.pubkey(), index)?],
                    &format!("Execute transaction {index}/{}", plan.messages.len()),
                )
                .await?;
            verify_stored_until(
                &client,
                &plan,
                |after| after.executed_transaction_index == index,
                "executed transaction",
            )
            .await?;
        }
    }
}
