# Native Squads batches with a Ledger

A native Batch holds multiple transactions under one proposal. Members vote once on that proposal. After approval, the transactions execute in order. Execution is not atomic across the batch. Each submission still needs a wallet signature.

These commands support version 1 JSON plans with base58 legacy Solana messages, one writable vault signer, and no address lookup tables or additional signing PDAs. They use the Squads V4 program `SQDS4ep65T869zMMBKyuUq6aD6EgTu8psMjkvj52pCf`.

## Build on the signing Mac

From this repository's checkout:

```sh
git fetch origin
git switch jag/eng-1708-native-batch
git pull --ff-only origin jag/eng-1708-native-batch
cargo install --locked --path cli --force
squads-multisig-cli batch-create --help
```

This builds the CLI. Node.js, Anchor, and a Solana program build are not required. The CLI uses its existing Solana remote-wallet support for `--keypair 'usb://ledger?key=60851'`. Confirm the Ledger's public address matches the plan's `member` before creating or adding transactions. Activation and execution also support other members with the required permission.

## Plan format

```json
{
  "version": 1,
  "genesisHash": "SOLANA_CLUSTER_GENESIS_HASH",
  "squad": {
    "multisig": "MULTISIG_ADDRESS",
    "vault": "VAULT_ADDRESS",
    "vaultIndex": 0
  },
  "member": "CREATOR_ADDRESS",
  "batchIndex": "NEXT_MULTISIG_TRANSACTION_INDEX",
  "messages": ["BASE58_LEGACY_MESSAGE", "BASE58_LEGACY_MESSAGE"]
}
```

Each inner message uses the default all-zero blockhash. The CLI generates fresh blockhashes for the outer transactions that the Ledger signs. The plan contains instructions and public addresses, not private keys. The `batchIndex` must equal the live multisig transaction index plus one at creation. If another proposal consumes that index, prepare and review a new plan. The CLI never silently selects another index.

Copy the reviewed plan and its decoded review onto the signing Mac. Compare `shasum -a 256 plan.json` with the hash recorded during preparation. `batch-review` prints the same file hash, the programs, raw instruction bytes, and account permissions. It does not decode application-specific instructions, so retain the accompanying decoded review.

## Submit and approve

Set `RPC_URL` to your approved endpoint and `LEDGER` to your existing Ledger URI. The examples assume the reviewed file is named `plan.json` in the current directory.

```sh
LEDGER='usb://ledger?key=60851'
squads-multisig-cli batch-review --plan plan.json
squads-multisig-cli batch-create --plan plan.json --rpc-url "$RPC_URL" --keypair "$LEDGER"
squads-multisig-cli batch-add-transactions --plan plan.json --rpc-url "$RPC_URL" --keypair "$LEDGER"
squads-multisig-cli batch-verify --plan plan.json --rpc-url "$RPC_URL"
squads-multisig-cli batch-activate --plan plan.json --rpc-url "$RPC_URL" --keypair "$LEDGER"
```

Run each command separately and inspect its output. `batch-create` creates an empty Draft and does not approve it. `batch-add-transactions` checks the existing stored messages and submits the remaining messages, one transaction at a time. `batch-activate` requires every message to be stored and match the plan. It makes the proposal available for voting without casting a vote.

Every submission is simulated before signing. The CLI displays the SHA-256 hash, encoded in base58, of the exact outer message passed to the Ledger. Compare it if your Ledger displays a message hash. The signer also pays fees and account rent. Default compute settings are 1,400,000 units and 5,000 micro-lamports per unit, configurable with `--compute-unit-limit` and `--compute-unit-price`.

Members review the same plan and run `batch-verify` before using their existing approval command:

```sh
squads-multisig-cli proposal-vote --rpc-url "$RPC_URL" --keypair "$LEDGER" \
  --multisig-pubkey MULTISIG_ADDRESS --transaction-index BATCH_INDEX --action approve
```

`MULTISIG_ADDRESS` and `BATCH_INDEX` must be the values in the reviewed plan. The member's normal approval command works for a Batch proposal too.

## Execute and resume

Once the proposal is Approved and its time lock has elapsed:

```sh
squads-multisig-cli batch-execute --plan plan.json --rpc-url "$RPC_URL" --keypair "$LEDGER"
```

The CLI verifies all unexecuted transactions before proceeding and reads the execution index after each confirmed transaction. If adding or executing stops, rerun that same command with the same plan. Do not rerun `batch-create` to resume. RPC failures are reported; the CLI does not automatically resend a transaction after an uncertain submission.

The program clears each executed batch transaction's contents. After execution begins, verification reports the executed count and compares only the remaining stored transactions with the plan. Keep the plan, review, and printed signatures as the record of what was submitted.

## Tests

```sh
cargo test --locked -p squads-multisig-cli
SQUADS_TEST_PLAN=/path/to/plan.json cargo test --locked -p squads-multisig-cli checks_prepared_plan_packet_sizes -- --ignored --nocapture
SQUADS_TEST_PROGRAM=/path/to/reviewed-squads.so cargo test --locked -p squads-multisig-cli executes_batch_on_local_validator -- --ignored --nocapture
```

The integration test requires `solana-test-validator` on PATH. It starts its own localhost validator on port 19099 using the supplied program, generates local test members, and checks draft storage, changed-plan rejection, three required approvals, ordered execution, and resuming after one transaction. It submits nothing to a public cluster. These software tests do not exercise a physical Ledger.
