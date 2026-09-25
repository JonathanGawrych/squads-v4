use eyre::Result;
use serde_json::{json, Value};
use solana_sdk::{bs58, hash::Hash, message::Message, pubkey::Pubkey, system_instruction};
use squads_multisig::{
    anchor_lang::{AnchorDeserialize, InstructionData},
    pda::get_vault_pda,
    squads_multisig_program::{self as program, instruction, ProposalCreateArgs},
    state::VaultTransactionMessage,
};

use super::{
    commands::{add_instruction, create_instructions, execute_instruction},
    plan::{compare_message, Plan},
};

fn fixture(multisig: Pubkey, member: Pubkey, genesis: Hash, recipient: Pubkey) -> Value {
    let vault = get_vault_pda(&multisig, 0, None).0;
    let messages: Vec<_> = [10_000_000, 20_000_000]
        .into_iter()
        .map(|amount| {
            let message = Message::new(
                &[system_instruction::transfer(&vault, &recipient, amount)],
                Some(&vault),
            );
            bs58::encode(message.serialize()).into_string()
        })
        .collect();
    json!({"version":1,"genesisHash":genesis.to_string(),"squad":{"multisig":multisig.to_string(),"vault":vault.to_string(),"vaultIndex":0},"member":member.to_string(),"batchIndex":"1","messages":messages})
}

fn sample() -> Value {
    fixture(
        Pubkey::new_unique(),
        Pubkey::new_unique(),
        Hash::new_unique(),
        Pubkey::new_unique(),
    )
}

fn parse(value: &Value) -> Result<Plan> {
    Plan::parse(&serde_json::to_vec(value)?)
}

#[test]
fn rejects_invalid_plan_identity_and_message_data() {
    let value = sample();
    for (pointer, replacement) in [
        ("/version", json!(2)),
        ("/batchIndex", json!("0")),
        ("/genesisHash", json!("wrong")),
        ("/squad/vault", json!(Pubkey::new_unique().to_string())),
        ("/messages", json!([])),
        ("/messages/0", json!("invalid base58")),
    ] {
        let mut bad = value.clone();
        *bad.pointer_mut(pointer).unwrap() = replacement;
        assert!(parse(&bad).is_err(), "accepted {pointer}");
    }
    let mut bytes = bs58::decode(value["messages"][0].as_str().unwrap())
        .into_vec()
        .unwrap();
    bytes.push(0);
    let mut bad = value.clone();
    bad["messages"][0] = json!(bs58::encode(bytes).into_string());
    assert!(parse(&bad).is_err());
    let vault = parse(&value).unwrap().vault;
    let extra_signer = Pubkey::new_unique();
    let message = Message::new(
        &[system_instruction::transfer(&extra_signer, &vault, 1)],
        Some(&vault),
    );
    bad["messages"][0] = json!(bs58::encode(message.serialize()).into_string());
    assert!(parse(&bad).is_err());
}

#[test]
fn preserves_order_bytes_and_permissions_and_rejects_mutation() -> Result<()> {
    let plan = parse(&sample())?;
    let mut stored: VaultTransactionMessage = plan.messages[0].clone().try_into()?;
    compare_message(&stored, &plan.messages[0])?;
    assert!(compare_message(&stored, &plan.messages[1]).is_err());
    stored.instructions[0].data[4] ^= 1;
    assert!(compare_message(&stored, &plan.messages[0]).is_err());
    let mut stored: VaultTransactionMessage = plan.messages[0].clone().try_into()?;
    stored.num_writable_non_signers = 0;
    assert!(compare_message(&stored, &plan.messages[0]).is_err());
    Ok(())
}

#[test]
fn creates_draft_and_uses_distinct_batch_transaction_addresses() -> Result<()> {
    let plan = parse(&sample())?;
    let instructions = create_instructions(&plan);
    assert_eq!(instructions.len(), 2);
    let args = ProposalCreateArgs::deserialize(&mut &instructions[1].data[8..])?;
    assert!(args.draft);
    assert_eq!(args.transaction_index, 1);
    let first = add_instruction(&plan, 1)?;
    let second = add_instruction(&plan, 2)?;
    assert_ne!(first.accounts[3].pubkey, second.accounts[3].pubkey);
    assert_eq!(first.accounts[3].pubkey, plan.transaction_address(1).0);
    assert!(add_instruction(&plan, 0).is_err());
    assert!(add_instruction(&plan, 3).is_err());
    let execution = execute_instruction(&plan, plan.member, 1)?;
    assert_eq!(
        execution.data,
        instruction::BatchExecuteTransaction {}.data()
    );
    assert!(execution
        .accounts
        .iter()
        .filter(|account| account.pubkey == plan.vault)
        .all(|account| !account.is_signer && account.is_writable));
    Ok(())
}

/// Check all outer transaction sizes for an operator's prepared plan without RPC access.
#[test]
#[ignore]
fn checks_prepared_plan_packet_sizes() -> Result<()> {
    use super::commands::activate_instruction;
    use solana_sdk::{
        compute_budget::ComputeBudgetInstruction,
        message::{v0, VersionedMessage},
        signature::Signature,
        transaction::VersionedTransaction,
    };
    let plan = Plan::read(std::path::Path::new(&std::env::var("SQUADS_TEST_PLAN")?))?;
    let mut groups = vec![
        create_instructions(&plan),
        vec![activate_instruction(&plan, plan.member)],
    ];
    for index in 1..=plan.messages.len() as u32 {
        groups.push(vec![add_instruction(&plan, index)?]);
        groups.push(vec![execute_instruction(&plan, plan.member, index)?]);
    }
    let mut largest = 0;
    for group in groups {
        let mut instructions = vec![
            ComputeBudgetInstruction::set_compute_unit_limit(1_400_000),
            ComputeBudgetInstruction::set_compute_unit_price(5000),
        ];
        instructions.extend(group);
        let message = VersionedMessage::V0(v0::Message::try_compile(
            &plan.member,
            &instructions,
            &[],
            Hash::default(),
        )?);
        let transaction = VersionedTransaction {
            signatures: vec![Signature::default()],
            message,
        };
        let size = bincode::serialize(&transaction)?.len();
        eyre::ensure!(size <= 1232, "Outer transaction is too large: {size}");
        largest = largest.max(size);
    }
    println!(
        "Checked {} inner transactions; largest outer transaction: {largest} bytes",
        plan.messages.len()
    );
    Ok(())
}

/// Run explicitly with SQUADS_TEST_PROGRAM pointing to reviewed Squads program bytes.
/// Starts its own localhost validator and never connects to a public cluster.
#[tokio::test]
#[ignore]
async fn executes_batch_on_local_validator() -> Result<()> {
    use super::{
        commands::activate_instruction,
        rpc::{read_multisig, verify_stored},
    };
    use base64::{engine::general_purpose::STANDARD, Engine};
    use solana_sdk::{
        commitment_config::CommitmentConfig,
        instruction::Instruction,
        message::{v0, VersionedMessage},
        signature::Keypair,
        signer::Signer,
        transaction::VersionedTransaction,
    };
    use squads_multisig::{
        anchor_lang::{AccountSerialize, ToAccountMetas},
        pda::get_multisig_pda,
        solana_rpc_client::nonblocking::rpc_client::RpcClient,
        squads_multisig_program::{accounts, ProposalVoteArgs},
        state::{Member, Multisig, Permission, Permissions, ProposalStatus},
    };
    use std::{
        fs,
        process::{Child, Command, Stdio},
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    struct Validator(Child);
    impl Drop for Validator {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    async fn send(
        client: &RpcClient,
        signer: &Keypair,
        instructions: &[Instruction],
    ) -> Result<()> {
        let message = VersionedMessage::V0(v0::Message::try_compile(
            &signer.pubkey(),
            instructions,
            &[],
            client.get_latest_blockhash().await?,
        )?);
        let transaction = VersionedTransaction::try_new(message, &[signer])?;
        client.send_and_confirm_transaction(&transaction).await?;
        Ok(())
    }

    let program_path = std::env::var("SQUADS_TEST_PROGRAM")?;
    let directory = std::env::temp_dir().join(format!(
        "squads-cli-batch-test-{}",
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    ));
    fs::create_dir(&directory)?;
    let signers: Vec<_> = (0..5).map(|_| Keypair::new()).collect();
    let create_key = Pubkey::new_unique();
    let (multisig_address, bump) = get_multisig_pda(&create_key, None);
    let mut members: Vec<_> = signers
        .iter()
        .map(|signer| Member {
            key: signer.pubkey(),
            permissions: Permissions::from_vec(&[
                Permission::Initiate,
                Permission::Vote,
                Permission::Execute,
            ]),
        })
        .collect();
    members.sort_by_key(|member| member.key);
    let multisig = Multisig {
        create_key,
        config_authority: Pubkey::default(),
        threshold: 3,
        time_lock: 0,
        transaction_index: 0,
        stale_transaction_index: 0,
        rent_collector: None,
        bump,
        members,
    };
    let mut data = Vec::new();
    multisig.try_serialize(&mut data)?;
    data.resize(Multisig::size(5), 0);
    let account = json!({"pubkey":multisig_address.to_string(),"account":{"lamports":100_000_000,"data":[STANDARD.encode(data),"base64"],"owner":program::ID.to_string(),"executable":false,"rentEpoch":0}});
    let account_path = directory.join("multisig.json");
    fs::write(&account_path, serde_json::to_vec(&account)?)?;
    let log = fs::File::create(directory.join("validator.log"))?;
    let mut validator = Validator(
        Command::new("solana-test-validator")
            .args([
                "--reset",
                "--quiet",
                "--rpc-port",
                "19099",
                "--faucet-port",
                "19101",
                "--gossip-port",
                "19102",
                "--dynamic-port-range",
                "19103-19130",
                "--bind-address",
                "127.0.0.1",
                "--ledger",
            ])
            .arg(directory.join("ledger"))
            .args([
                "--bpf-program",
                &program::ID.to_string(),
                &program_path,
                "--account",
                &multisig_address.to_string(),
            ])
            .arg(account_path)
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log))
            .spawn()?,
    );
    let client = RpcClient::new_with_commitment(
        "http://127.0.0.1:19099".to_string(),
        CommitmentConfig::confirmed(),
    );
    let mut ready = false;
    for _ in 0..120 {
        if let Some(status) = validator.0.try_wait()? {
            return Err(eyre::eyre!(
                "Validator stopped: {status}; logs at {}",
                directory.display()
            ));
        }
        if let Ok(slot) = client.get_slot().await {
            if slot >= 2 {
                ready = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    eyre::ensure!(
        ready,
        "Local validator did not start; logs at {}",
        directory.display()
    );
    let recipient = Pubkey::new_unique();
    let mut source = fixture(
        multisig_address,
        signers[0].pubkey(),
        client.get_genesis_hash().await?,
        recipient,
    );
    let plan = parse(&source)?;
    for address in [
        signers[0].pubkey(),
        signers[1].pubkey(),
        signers[2].pubkey(),
        plan.vault,
    ] {
        let signature = client.request_airdrop(&address, 1_000_000_000).await?;
        for _ in 0..120 {
            if client.confirm_transaction(&signature).await? {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        eyre::ensure!(
            client.confirm_transaction(&signature).await?,
            "Airdrop not confirmed"
        );
    }
    read_multisig(&client, &plan).await?;
    send(&client, &signers[0], &create_instructions(&plan)).await?;
    let (batch, proposal) = verify_stored(&client, &plan).await?;
    assert_eq!(batch.size, 0);
    assert!(matches!(proposal.status, ProposalStatus::Draft { .. }));
    send(&client, &signers[0], &[add_instruction(&plan, 1)?]).await?;
    let (batch, _) = verify_stored(&client, &plan).await?;
    assert_eq!(batch.size, 1);
    source["messages"][0] = source["messages"][1].clone();
    assert!(verify_stored(&client, &parse(&source)?).await.is_err());
    send(
        &client,
        &signers[0],
        &[add_instruction(&plan, batch.size + 1)?],
    )
    .await?;
    verify_stored(&client, &plan).await?;
    send(
        &client,
        &signers[0],
        &[activate_instruction(&plan, signers[0].pubkey())],
    )
    .await?;
    for (index, signer) in signers.iter().take(3).enumerate() {
        let vote = Instruction {
            program_id: program::ID,
            accounts: accounts::ProposalVote {
                multisig: plan.multisig,
                member: signer.pubkey(),
                proposal: plan.proposal_address().0,
            }
            .to_account_metas(None),
            data: instruction::ProposalApprove {
                args: ProposalVoteArgs { memo: None },
            }
            .data(),
        };
        send(&client, signer, &[vote]).await?;
        if index == 1 {
            assert!(send(
                &client,
                &signers[0],
                &[execute_instruction(&plan, signers[0].pubkey(), 1)?]
            )
            .await
            .is_err());
        }
    }
    for index in 1..=2 {
        let (before, _) = verify_stored(&client, &plan).await?;
        assert_eq!(before.executed_transaction_index + 1, index);
        send(
            &client,
            &signers[0],
            &[execute_instruction(&plan, signers[0].pubkey(), index)?],
        )
        .await?;
        let (after, _) = verify_stored(&client, &plan).await?;
        assert_eq!(after.executed_transaction_index, index);
    }
    let (_, proposal) = verify_stored(&client, &plan).await?;
    assert!(matches!(proposal.status, ProposalStatus::Executed { .. }));
    assert_eq!(client.get_balance(&recipient).await?, 30_000_000);
    drop(validator);
    fs::remove_dir_all(directory)?;
    Ok(())
}
