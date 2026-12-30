//! Ed25519 wallet operations for IUNA, including both sides of an HTLC atomic swap.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::{
        RwLock,
        atomic::{AtomicU32, Ordering},
    },
};

use anyhow::{Result, bail};
use ed25519_dalek::{Signer, SigningKey, VerifyingKey};

use sha2::{Digest, Sha256};

use crate::consensus::{
    Address, Amount, Condition, ConsensusState, Hash, HtlcCondition, Input, KeyRef,
    LEDGER_TARGET_INTERVAL_HEARTBEATS, OutPoint, Output, PROTOCOL_VERSION, PublicKey, Sidecar,
    TRANSACTION_VERSION, TicketInput, TicketTransaction, Transaction, UNITS_PER_IUNA, Witness,
    address_from_public_key, chain_params, input_values, next_block_transaction_version,
    tagged_hash, ticket_fee, validate_pending_ticket, validate_pending_transaction,
};

use super::consensus_node::{
    ChainRepository, MAX_LEDGER_TRANSACTION_BYTES, MAX_TICKET_BYTES, MIN_RELAY_OUTPUT_VALUE, Node,
    TICKET_REPLACEMENT_FEE_FACTOR, minimum_relay_fee,
};

/// Keeps automatic consolidation tickets comfortably below the 16 KiB Heartbeat limit while
/// still collapsing dust at each ten-Heartbeat purchase.
pub const AUTOMATIC_TICKET_MAX_INPUTS: usize = 32;
/// Recovery scans this deterministic window even when older addresses have already been emptied.
pub const WALLET_ADDRESS_SCAN_LIMIT: u32 = 1_000;
/// The browser wallet's gap limit: it scans this many unused addresses past the last used one.
const BROWSER_WALLET_GAP_LIMIT: u32 = 20;
/// Change goes to indexes below this, so a browser wallet's gap scan never has to pass the scan
/// limit. Once every index here has been used, change reuses an address that holds nothing.
pub const WALLET_CHANGE_ADDRESS_LIMIT: u32 = WALLET_ADDRESS_SCAN_LIMIT - BROWSER_WALLET_GAP_LIMIT;
/// An HTLC the wallet locks times out at least an hour away: claims and refunds can be delayed by
/// Ledger censorship, so a shorter swap leaves the counterparty too little time.
pub const MIN_HTLC_TIMEOUT_HEARTBEATS: u64 = 60;
/// And at most four weeks away, so a mistyped timeout cannot lock the funds for good.
pub const MAX_HTLC_TIMEOUT_HEARTBEATS: u64 = 4 * 7 * 24 * 60;

/// Canonical bytes of one signed ticket input: the outpoint (32 + 4), the public key (32) and the
/// length-prefixed Ed25519 signature (4 + 64). Version 3 Ledger inputs have the same size.
const SIGNED_INPUT_BYTES: usize = 136;
/// Canonical bytes of one signed version 4 Ledger key input: the outpoint (32 + 4), the condition
/// tag and scheme (1 + 1), the length-prefixed public key (4 + 32), the witness tag (1) and the
/// length-prefixed Ed25519 signature (4 + 64). Estimates use it in every version: a version 3
/// input is smaller, so they never fall short.
const LEDGER_INPUT_BYTES: usize = 143;
const OUTPUT_BYTES: usize = 40;
/// A Ledger transaction's version, input count and output count.
const TRANSACTION_FIXED_BYTES: usize = 10;
/// A ticket's version, input count, budget, duration, mining key, lottery seed and change flag.
const TICKET_FIXED_BYTES: usize = 87;

/// Canonical size of a signed Ledger transaction with these many inputs and outputs.
pub fn transaction_size(inputs: usize, outputs: usize) -> usize {
    TRANSACTION_FIXED_BYTES + inputs * LEDGER_INPUT_BYTES + outputs * OUTPUT_BYTES
}

/// Most inputs one Ledger transaction with `outputs` outputs can spend and still be mined.
pub fn max_transaction_inputs(outputs: usize) -> usize {
    (MAX_LEDGER_TRANSACTION_BYTES - TRANSACTION_FIXED_BYTES - outputs * OUTPUT_BYTES)
        / LEDGER_INPUT_BYTES
}

/// Most inputs a transfer spends. It allows for change, so sending exactly a `TransferLimit`
/// value, which needs none, selects the same inputs.
pub fn max_transfer_inputs() -> usize {
    max_transaction_inputs(2)
}

/// Encoded size of a ticket with `inputs` signed inputs and change.
fn ticket_size(inputs: usize) -> usize {
    TICKET_FIXED_BYTES + inputs * SIGNED_INPUT_BYTES + OUTPUT_BYTES
}

/// A wallet output with the key that spends it.
#[derive(Clone)]
struct Coin {
    point: OutPoint,
    value: Amount,
    key: SigningKey,
}

/// The inputs, budget and fee of an automatic ticket that has to outbid others.
struct TicketPlan {
    coins: Vec<Coin>,
    total: Amount,
    budget: Amount,
    fee: Amount,
}

/// Plans a ticket for a Heartbeat without room for everyone: the highest budget up to `budget`,
/// then the lowest fee. More inputs fund more but make the ticket larger and its fee, given by
/// `fee_for` its size, higher. `coins` are sorted largest first; `required` is always spent. The
/// largest coin stays free when the others do as well without it. `None` when no selection pays
/// its fee from at most the budget and leaves `minimum_budget`.
fn plan_contested_ticket(
    mut coins: Vec<Coin>,
    required: Option<Coin>,
    budget: Amount,
    minimum_budget: Amount,
    fee_for: impl Fn(usize) -> Amount,
) -> Option<TicketPlan> {
    let best = |coins: &[&Coin]| {
        let mut total: Amount = 0;
        let mut best = None::<(Amount, Reverse<Amount>, usize, Amount)>;
        for (index, coin) in coins.iter().take(AUTOMATIC_TICKET_MAX_INPUTS).enumerate() {
            total = total.saturating_add(coin.value);
            let fee = fee_for(ticket_size(index + 1));
            let affordable = budget.min(total.saturating_sub(fee));
            if affordable < minimum_budget || fee > affordable {
                continue;
            }
            if best.is_none_or(|(budget, best_fee, ..)| {
                (affordable, Reverse(fee)) > (budget, best_fee)
            }) {
                best = Some((affordable, Reverse(fee), index + 1, total));
            }
        }
        best
    };
    let selection = |skip: usize| {
        required
            .iter()
            .chain(coins.iter().skip(skip))
            .collect::<Vec<_>>()
    };
    let any = best(&selection(0))?;
    let (skip, (budget, Reverse(fee), inputs, total)) = match best(&selection(1)) {
        Some(others) if (others.0, others.1) >= (any.0, any.1) => (1, others),
        _ => (0, any),
    };
    coins.drain(..skip.min(coins.len()));
    let coins = required.into_iter().chain(coins).take(inputs).collect();
    Some(TicketPlan {
        coins,
        total,
        budget,
        fee,
    })
}

/// Most inputs one ticket with change can spend and still fit in a Heartbeat.
pub fn max_ticket_inputs() -> usize {
    (MAX_TICKET_BYTES - TICKET_FIXED_BYTES - OUTPUT_BYTES) / SIGNED_INPUT_BYTES
}

/// The most the wallet can move in one Ledger transaction: its largest spendable outputs, as many
/// as transfer selection spends at once.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TransferLimit {
    pub inputs: usize,
    pub value: Amount,
    /// The relay minimum for a transaction spending all of those inputs to one recipient.
    pub minimum_fee: Amount,
}

impl TransferLimit {
    pub fn from_values(mut values: Vec<Amount>) -> Self {
        values.sort_unstable_by(|left, right| right.cmp(left));
        values.truncate(max_transfer_inputs());
        let inputs = values.len();
        Self {
            inputs,
            value: values.into_iter().fold(0, Amount::saturating_add),
            minimum_fee: if inputs == 0 {
                0
            } else {
                minimum_relay_fee(transaction_size(inputs, 1))
            },
        }
    }
}

/// An amount in IUNA for messages, without trailing zeros.
fn iuna_label(units: Amount) -> String {
    let whole = units / UNITS_PER_IUNA;
    let fraction = units % UNITS_PER_IUNA;
    if fraction == 0 {
        return whole.to_string();
    }
    let digits = format!("{fraction:08}");
    format!("{whole}.{}", digits.trim_end_matches('0'))
}

const RECEIVE_BRANCH: u8 = 0;
const CHANGE_BRANCH: u8 = 1;

pub struct Wallet {
    signing_key: SigningKey,
    key_cache: RwLock<BTreeMap<Address, SigningKey>>,
    change_cursor: AtomicU32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TicketParameters {
    pub budget: Amount,
    pub duration: u64,
    pub fee: Amount,
    pub mining_public_key: PublicKey,
    pub lottery_seed: Hash,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubmissionReceipt {
    pub id: Hash,
    pub fee: Amount,
}

/// How an HTLC output is spent: claimed with the preimage, or refunded after the timeout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HtlcSpend {
    Claim { preimage: Hash },
    Refund,
}

impl Wallet {
    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self {
            signing_key: SigningKey::from_bytes(&seed),
            key_cache: RwLock::new(BTreeMap::new()),
            change_cursor: AtomicU32::new(0),
        }
    }

    pub fn public_key(&self) -> PublicKey {
        self.signing_key.verifying_key().to_bytes()
    }

    pub fn address(&self) -> Address {
        address_from_public_key(&self.public_key())
    }

    pub fn receive_address(&self, index: u32) -> Address {
        address_from_public_key(
            &self
                .child_key(RECEIVE_BRANCH, index)
                .verifying_key()
                .to_bytes(),
        )
    }

    pub fn change_address(&self, index: u32) -> Address {
        address_from_public_key(
            &self
                .child_key(CHANGE_BRANCH, index)
                .verifying_key()
                .to_bytes(),
        )
    }

    pub fn owned_addresses(&self) -> BTreeSet<Address> {
        self.keyring().keys().copied().collect()
    }

    /// This wallet's key for the atomic swap locked by `payment_hash`: the key it claims with, or
    /// refunds with. It follows from the seed and the hash alone, so a restored wallet can still
    /// spend an HTLC whose condition was kept.
    pub fn swap_key(&self, payment_hash: &Hash) -> KeyRef {
        KeyRef::ed25519(
            self.swap_signing_key(payment_hash)
                .verifying_key()
                .to_bytes(),
        )
    }

    /// The condition of an HTLC this wallet funds: `recipient` claims it with the preimage of
    /// `payment_hash`, or this wallet's swap key takes it back from `timeout_height` on.
    pub fn htlc_condition(
        &self,
        payment_hash: Hash,
        recipient: KeyRef,
        timeout_height: u64,
    ) -> HtlcCondition {
        HtlcCondition {
            payment_hash,
            refund: self.swap_key(&payment_hash),
            recipient,
            timeout_height,
        }
    }

    /// Pays `amount` into an HTLC with `condition`. The HTLC is output 0 of the transaction.
    pub fn submit_htlc_lock<R: ChainRepository>(
        &self,
        node: &mut Node<R>,
        condition: &HtlcCondition,
        amount: Amount,
        fee: Amount,
    ) -> Result<SubmissionReceipt> {
        let tip = node.chain().tip();
        if next_block_transaction_version(tip) < TRANSACTION_VERSION {
            bail!(
                "HTLCs can be spent from Heartbeat {} on; lock one after that",
                chain_params().transaction_v4_height
            );
        }
        let earliest = tip.height.saturating_add(MIN_HTLC_TIMEOUT_HEARTBEATS);
        let latest = tip.height.saturating_add(MAX_HTLC_TIMEOUT_HEARTBEATS);
        if !(earliest..=latest).contains(&condition.timeout_height) {
            bail!("the HTLC timeout must lie between Heartbeat {earliest} and {latest}");
        }
        if VerifyingKey::from_bytes(&condition.recipient.public_key).is_err() {
            bail!("the HTLC recipient is not a valid Ed25519 public key");
        }
        if condition.recipient == condition.refund {
            bail!("the HTLC recipient must be the counterparty's key, not this wallet's");
        }
        let address = Condition::Htlc(condition.clone()).address();
        self.submit_transaction(node, address, amount, fee)
    }

    /// Spends an HTLC output to a fresh change address of this wallet, paying `fee`.
    pub fn build_htlc_spend(
        &self,
        state: &ConsensusState,
        reserved_inputs: &BTreeSet<OutPoint>,
        previous_output: OutPoint,
        condition: &HtlcCondition,
        spend: HtlcSpend,
        fee: Amount,
    ) -> Result<Transaction> {
        if reserved_inputs.contains(&previous_output) {
            bail!("the HTLC output is already being spent by a pending transaction");
        }
        let output = state
            .utxos
            .get(&previous_output)
            .ok_or_else(|| anyhow::anyhow!("the HTLC output is not unspent"))?;
        let htlc = Condition::Htlc(condition.clone());
        if output.owner != htlc.address() {
            bail!("the HTLC condition does not match the output's owner");
        }
        let key = self.swap_signing_key(&condition.payment_hash);
        let public_key = key.verifying_key().to_bytes();
        let witness = match spend {
            HtlcSpend::Claim { preimage } => {
                if condition.recipient.public_key != public_key {
                    bail!("this wallet does not hold the HTLC's recipient key");
                }
                if <[u8; 32]>::from(Sha256::digest(preimage)) != condition.payment_hash {
                    bail!("the preimage does not match the HTLC's payment hash");
                }
                Witness::HtlcClaim {
                    preimage,
                    signature: Vec::new(),
                }
            }
            HtlcSpend::Refund => {
                if condition.refund.public_key != public_key {
                    bail!("this wallet does not hold the HTLC's refund key");
                }
                if state.height < condition.timeout_height {
                    bail!(
                        "the HTLC can be refunded from Heartbeat {} on",
                        condition.timeout_height
                    );
                }
                Witness::HtlcRefund {
                    signature: Vec::new(),
                }
            }
        };
        let value = output
            .value
            .checked_sub(fee)
            .filter(|value| *value > 0)
            .ok_or_else(|| anyhow::anyhow!("the fee must be below the HTLC's value"))?;
        let change_key = self.fresh_change_key(state)?;
        let mut transaction = Transaction {
            version: TRANSACTION_VERSION,
            inputs: vec![Input {
                previous_output,
                condition: htlc,
                witness,
            }],
            outputs: vec![Output {
                owner: address_from_public_key(&change_key.verifying_key().to_bytes()),
                value,
            }],
        };
        let digest = transaction.signing_digest(0, &[output.value])?;
        *transaction.inputs[0].signature_mut() = self.sign_with_key(&key, &digest).to_vec();
        validate_pending_transaction(state, &transaction)?;
        Ok(transaction)
    }

    pub fn submit_htlc_spend<R: ChainRepository>(
        &self,
        node: &mut Node<R>,
        previous_output: OutPoint,
        condition: &HtlcCondition,
        spend: HtlcSpend,
        fee: Amount,
    ) -> Result<SubmissionReceipt> {
        self.sync_change_cursor(node);
        self.release_change_on_error(|| {
            let transaction = self.build_htlc_spend(
                node.chain().tip(),
                &node.reserved_inputs(),
                previous_output,
                condition,
                spend,
                fee,
            )?;
            let id = transaction.id();
            let fee = node.submit_transaction(transaction)?;
            Ok(SubmissionReceipt { id, fee })
        })
    }

    /// Signs a non-empty Ledger candidate for a ticket whose mining key belongs to this wallet.
    /// Eligibility and transaction validity are checked by the node when the candidate is
    /// submitted; signing only proves that the winner authorized this exact content.
    pub fn sign_candidate(&self, mut candidate: Sidecar) -> Result<Sidecar> {
        if candidate.transactions.is_empty() {
            bail!("the unsigned deadline fallback must not be wallet-signed");
        }
        candidate.header.signature = self
            .signing_key
            .sign(&candidate.header.signing_digest())
            .to_bytes()
            .to_vec();
        Ok(candidate)
    }

    pub fn balance(&self, state: &ConsensusState) -> Amount {
        let keys = self.keyring();
        state
            .utxos
            .values()
            .filter(|output| keys.contains_key(&output.owner))
            .map(|output| output.value)
            .sum()
    }

    /// What the wallet can spend now: its balance without outputs a pending object spends.
    pub fn available(&self, state: &ConsensusState, reserved: &BTreeSet<OutPoint>) -> Amount {
        let keys = self.keyring();
        state
            .utxos
            .iter()
            .filter(|(point, output)| {
                keys.contains_key(&output.owner) && !reserved.contains(*point)
            })
            .map(|(_, output)| output.value)
            .sum()
    }

    pub fn build_transaction(
        &self,
        state: &ConsensusState,
        reserved_inputs: &BTreeSet<OutPoint>,
        recipient: Address,
        amount: Amount,
        fee: Amount,
    ) -> Result<Transaction> {
        self.build_payment(
            state,
            reserved_inputs,
            &[Output {
                owner: recipient,
                value: amount,
            }],
            fee,
            false,
            "This transfer",
        )
    }

    /// One Ledger transaction paying every output in `payments`, plus change. Change too small to
    /// relay is avoided with another input. Without one it is added to the fee if `raise_fee`
    /// allows that, and refused otherwise.
    fn build_payment(
        &self,
        state: &ConsensusState,
        reserved_inputs: &BTreeSet<OutPoint>,
        payments: &[Output],
        fee: Amount,
        raise_fee: bool,
        object: &str,
    ) -> Result<Transaction> {
        if payments.is_empty() || payments.iter().any(|payment| payment.value == 0) {
            bail!("Ledger amount must be positive");
        }
        let required = payments
            .iter()
            .try_fold(fee, |total, payment| total.checked_add(payment.value))
            .ok_or_else(|| anyhow::anyhow!("amount overflow"))?;
        let max_inputs = max_transaction_inputs(payments.len() + 1);
        let select =
            |required| self.select_inputs(state, reserved_inputs, required, max_inputs, object);
        let (mut selected, mut total) = select(required)?;
        if (payments.len() > 1 || total > required)
            && payments
                .iter()
                .any(|payment| payment.value < MIN_RELAY_OUTPUT_VALUE)
        {
            bail!(
                "{object} must send at least {} IUNA",
                iuna_label(MIN_RELAY_OUTPUT_VALUE)
            );
        }
        let too_small = |total: Amount| (1..MIN_RELAY_OUTPUT_VALUE).contains(&(total - required));
        if too_small(total)
            && let Some(with_change) = required.checked_add(MIN_RELAY_OUTPUT_VALUE)
            && let Ok((more, more_total)) = select(with_change)
        {
            let minimum_fee = minimum_relay_fee(transaction_size(more.len(), payments.len() + 1));
            if fee < minimum_fee {
                bail!(
                    "{object} needs a fee of at least {} IUNA",
                    iuna_label(minimum_fee)
                );
            }
            (selected, total) = (more, more_total);
        }
        if too_small(total) && !raise_fee {
            bail!(
                "{object} needs a fee of {} IUNA: the change is too small to send back",
                iuna_label(fee + (total - required))
            );
        }
        let mut outputs = payments.to_vec();
        if total > required && !too_small(total) {
            let change_key = self.fresh_change_key(state)?;
            outputs.push(Output {
                owner: address_from_public_key(&change_key.verifying_key().to_bytes()),
                value: total - required,
            });
        }
        let mut transaction = Transaction {
            version: next_block_transaction_version(state),
            inputs: selected
                .into_iter()
                .map(|(previous_output, key)| {
                    Input::key(previous_output, key.verifying_key().to_bytes())
                })
                .collect(),
            outputs,
        };
        let values = input_values(
            &state.utxos,
            transaction
                .inputs
                .iter()
                .map(|input| &input.previous_output),
            "missing Ledger input",
        )?;
        let digests = transaction.signing_digests(&values)?;
        for index in 0..transaction.inputs.len() {
            let key = transaction.inputs[index]
                .signer()
                .and_then(|signer| self.key_for_public_key(&signer.public_key))
                .ok_or_else(|| anyhow::anyhow!("selected Ledger input key is unavailable"))?;
            *transaction.inputs[index].signature_mut() =
                self.sign_with_key(&key, &digests.digest(index)?).to_vec();
        }
        validate_pending_transaction(state, &transaction)?;
        Ok(transaction)
    }

    pub fn submit_transaction<R: ChainRepository>(
        &self,
        node: &mut Node<R>,
        recipient: Address,
        amount: Amount,
        fee: Amount,
    ) -> Result<SubmissionReceipt> {
        self.submit_payment(
            node,
            &[Output {
                owner: recipient,
                value: amount,
            }],
            fee,
            false,
            "This transfer",
        )
    }

    /// Builds, signs and submits one Ledger transaction paying every output in `payments`. Change
    /// too small to relay joins the fee only if `raise_fee` allows that.
    pub fn submit_payment<R: ChainRepository>(
        &self,
        node: &mut Node<R>,
        payments: &[Output],
        fee: Amount,
        raise_fee: bool,
        object: &str,
    ) -> Result<SubmissionReceipt> {
        self.sync_change_cursor(node);
        self.release_change_on_error(|| {
            let transaction = self.build_payment(
                node.chain().tip(),
                &node.reserved_inputs(),
                payments,
                fee,
                raise_fee,
                object,
            )?;
            let id = transaction.id();
            let fee = node.submit_transaction(transaction)?;
            Ok(SubmissionReceipt { id, fee })
        })
    }

    pub fn build_ticket(
        &self,
        state: &ConsensusState,
        reserved_inputs: &BTreeSet<OutPoint>,
        parameters: TicketParameters,
    ) -> Result<TicketTransaction> {
        if parameters.budget == 0 || parameters.fee == 0 {
            bail!("ticket expenditure and fee must both be positive");
        }
        let required = parameters
            .budget
            .checked_add(parameters.fee)
            .ok_or_else(|| anyhow::anyhow!("amount overflow"))?;
        let (points, total) = self.select_inputs(
            state,
            reserved_inputs,
            required,
            max_ticket_inputs(),
            "This ticket",
        )?;
        self.build_ticket_from_inputs(state, parameters, required, points, total, None)
    }

    pub fn build_consolidating_ticket(
        &self,
        state: &ConsensusState,
        reserved_inputs: &BTreeSet<OutPoint>,
        parameters: TicketParameters,
    ) -> Result<TicketTransaction> {
        if parameters.budget == 0 || parameters.fee == 0 {
            bail!("ticket expenditure and fee must both be positive");
        }
        let required = parameters
            .budget
            .checked_add(parameters.fee)
            .ok_or_else(|| anyhow::anyhow!("amount overflow"))?;
        let (points, total) = self.select_consolidating_inputs(
            state,
            reserved_inputs,
            required,
            AUTOMATIC_TICKET_MAX_INPUTS,
        )?;
        // Continuous mining tickets already reveal the wallet's stable mining public key, so a
        // fresh change address adds no privacy. Returning change to the matching stable address
        // prevents long-running Ledger mining from exhausting the wallet's change branch.
        let mining_change_owner = self.address();
        self.build_ticket_from_inputs(
            state,
            parameters,
            required,
            points,
            total,
            Some(mining_change_owner),
        )
    }

    fn build_ticket_from_inputs(
        &self,
        state: &ConsensusState,
        parameters: TicketParameters,
        required: Amount,
        points: Vec<(OutPoint, SigningKey)>,
        total: Amount,
        fixed_change_owner: Option<Address>,
    ) -> Result<TicketTransaction> {
        let mut ticket = TicketTransaction {
            version: PROTOCOL_VERSION,
            inputs: points
                .into_iter()
                .map(|(previous_output, key)| TicketInput {
                    previous_output,
                    public_key: key.verifying_key().to_bytes(),
                    signature: Vec::new(),
                })
                .collect(),
            budget: parameters.budget,
            duration: parameters.duration,
            mining_public_key: parameters.mining_public_key,
            lottery_seed: parameters.lottery_seed,
            change: if total > required {
                Some(Output {
                    owner: match fixed_change_owner {
                        Some(owner) => owner,
                        None => {
                            let key = self.fresh_change_key(state)?;
                            address_from_public_key(&key.verifying_key().to_bytes())
                        }
                    },
                    value: total - required,
                })
            } else {
                None
            },
        };
        self.sign_ticket(state, &mut ticket)?;
        Ok(ticket)
    }

    fn sign_ticket(&self, state: &ConsensusState, ticket: &mut TicketTransaction) -> Result<()> {
        let values = input_values(
            &state.utxos,
            ticket.inputs.iter().map(|input| &input.previous_output),
            "missing ticket input",
        )?;
        let digests = ticket.signing_digests(&values)?;
        for index in 0..ticket.inputs.len() {
            let key = self
                .key_for_public_key(&ticket.inputs[index].public_key)
                .ok_or_else(|| anyhow::anyhow!("selected ticket input key is unavailable"))?;
            ticket.inputs[index].signature =
                self.sign_with_key(&key, &digests.digest(index)?).to_vec();
        }
        validate_pending_ticket(state, ticket)?;
        Ok(())
    }

    pub fn submit_ticket<R: ChainRepository>(
        &self,
        node: &mut Node<R>,
        parameters: TicketParameters,
    ) -> Result<SubmissionReceipt> {
        self.sync_change_cursor(node);
        self.release_change_on_error(|| {
            let ticket =
                self.build_ticket(node.chain().tip(), &node.reserved_inputs(), parameters)?;
            let id = ticket.id();
            let fee = node.submit_ticket(ticket)?;
            Ok(SubmissionReceipt { id, fee })
        })
    }

    /// Whether this wallet paid for `ticket`. Its mining key says nothing about that: anyone can
    /// fund a ticket for someone else's key.
    pub fn funds_ticket(&self, ticket: &TicketTransaction) -> bool {
        let keys = self.keyring();
        ticket
            .inputs
            .iter()
            .any(|input| keys.contains_key(&address_from_public_key(&input.public_key)))
    }

    /// Whether `ticket` comes from this wallet's continuous Ledger mining, also when that was
    /// before a restart. Only its tickets return change to the stable mining address. One that
    /// spends the whole balance has no change, and then counts too.
    pub fn is_automatic_ticket(&self, ticket: &TicketTransaction) -> bool {
        ticket.mining_public_key == self.public_key()
            && ticket.duration == LEDGER_TARGET_INTERVAL_HEARTBEATS
            && ticket
                .change
                .as_ref()
                .is_none_or(|change| change.owner == self.address())
            && self.funds_ticket(ticket)
    }

    /// Submits the ticket of continuous Ledger mining: `budget`, or what the wallet can afford
    /// down to `minimum_budget`. It pays the minimum fee while there is room, and otherwise what
    /// gets it into the next Heartbeat. When that would take more than the budget, it waits with
    /// the minimum fee instead.
    pub fn submit_automatic_ticket<R: ChainRepository>(
        &self,
        node: &mut Node<R>,
        budget: Amount,
        minimum_budget: Amount,
        lottery_seed: Hash,
    ) -> Result<SubmissionReceipt> {
        let reserved = node.reserved_inputs();
        let state = node.chain().tip();
        let maximum = self.maximum_consolidating_ticket_budget(state, &reserved, 1)?;
        if maximum < minimum_budget {
            bail!("insufficient available balance");
        }
        let mut parameters = TicketParameters {
            budget: budget.min(maximum),
            duration: LEDGER_TARGET_INTERVAL_HEARTBEATS,
            fee: 1,
            mining_public_key: self.public_key(),
            lottery_seed,
        };
        let mut ticket = self.build_consolidating_ticket(state, &reserved, parameters.clone())?;
        let space = node.ticket_space(None);
        if space.fee_for(ticket.canonical_size()) > 1 {
            // Every input costs space, so consolidating waits for a quieter time.
            let coins = self.spendable_coins(state, &reserved);
            if let Some(plan) = plan_contested_ticket(coins, None, budget, minimum_budget, |size| {
                space.fee_for(size)
            }) {
                parameters.budget = plan.budget;
                parameters.fee = plan.fee;
                ticket = self.build_planned_ticket(state, parameters, plan)?;
            }
        }
        let id = ticket.id();
        let fee = node.submit_ticket(ticket)?;
        Ok(SubmissionReceipt { id, fee })
    }

    /// Replaces this wallet's pending ticket `id` by one with a higher fee when others now keep it
    /// out of the next Heartbeat. The new ticket shares one input with the old one, so only one of
    /// them can be mined, and otherwise spends what suits it best. Returns `None` when the ticket
    /// still fits, or when a sufficient fee would exceed the budget.
    pub fn raise_ticket_fee<R: ChainRepository>(
        &self,
        node: &mut Node<R>,
        id: &Hash,
        minimum_budget: Amount,
    ) -> Result<Option<SubmissionReceipt>> {
        let Some(old) = node.pending_ticket(id) else {
            return Ok(None);
        };
        let state = node.chain().tip();
        let old_fee =
            ticket_fee(&state.utxos, old).ok_or_else(|| anyhow::anyhow!("missing ticket input"))?;
        let space = node.ticket_space(Some(id));
        if space.fee_for(old.canonical_size()) <= old_fee {
            return Ok(None);
        }
        let mut reserved = node.reserved_inputs();
        for input in &old.inputs {
            reserved.remove(&input.previous_output);
        }
        let mut coins = self.spendable_coins(state, &reserved);
        let shared = coins
            .iter()
            .position(|coin| {
                old.inputs
                    .iter()
                    .any(|input| input.previous_output == coin.point)
            })
            .map(|index| coins.remove(index))
            .ok_or_else(|| anyhow::anyhow!("this wallet does not fund the ticket"))?;
        let minimum_fee = old_fee.saturating_mul(TICKET_REPLACEMENT_FEE_FACTOR);
        let Some(plan) =
            plan_contested_ticket(coins, Some(shared), old.budget, minimum_budget, |size| {
                space.fee_for(size).max(minimum_fee)
            })
        else {
            return Ok(None);
        };
        let parameters = TicketParameters {
            budget: plan.budget,
            duration: old.duration,
            fee: plan.fee,
            mining_public_key: old.mining_public_key,
            lottery_seed: old.lottery_seed,
        };
        let ticket = self.build_planned_ticket(state, parameters, plan)?;
        let id = ticket.id();
        let fee = node.submit_ticket(ticket)?;
        Ok(Some(SubmissionReceipt { id, fee }))
    }

    fn build_planned_ticket(
        &self,
        state: &ConsensusState,
        parameters: TicketParameters,
        plan: TicketPlan,
    ) -> Result<TicketTransaction> {
        let required = plan.budget + plan.fee;
        let points = plan
            .coins
            .into_iter()
            .map(|coin| (coin.point, coin.key))
            .collect();
        self.build_ticket_from_inputs(
            state,
            parameters,
            required,
            points,
            plan.total,
            Some(self.address()),
        )
    }

    /// This wallet's confirmed outputs outside `reserved`, largest first.
    fn spendable_coins(&self, state: &ConsensusState, reserved: &BTreeSet<OutPoint>) -> Vec<Coin> {
        let keys = self.keyring();
        let mut coins = state
            .utxos
            .iter()
            .filter(|(point, _)| !reserved.contains(*point))
            .filter_map(|(point, output)| {
                keys.get(&output.owner).map(|key| Coin {
                    point: point.clone(),
                    value: output.value,
                    key: key.clone(),
                })
            })
            .collect::<Vec<_>>();
        coins.sort_by(|left, right| {
            right
                .value
                .cmp(&left.value)
                .then_with(|| left.point.cmp(&right.point))
        });
        coins
    }

    /// Largest ticket budget the automatic selector can fund with its bounded input set.
    pub fn maximum_consolidating_ticket_budget(
        &self,
        state: &ConsensusState,
        reserved_inputs: &BTreeSet<OutPoint>,
        fee: Amount,
    ) -> Result<Amount> {
        let keys = self.keyring();
        let mut values = state
            .utxos
            .iter()
            .filter_map(|(point, output)| {
                (!reserved_inputs.contains(point) && keys.contains_key(&output.owner))
                    .then_some(output.value)
            })
            .collect::<Vec<_>>();
        values.sort_unstable_by(|left, right| right.cmp(left));
        let total = values
            .into_iter()
            .take(AUTOMATIC_TICKET_MAX_INPUTS)
            .try_fold(0_u64, |total, value| {
                total
                    .checked_add(value)
                    .ok_or_else(|| anyhow::anyhow!("balance overflow"))
            })?;
        Ok(total.saturating_sub(fee))
    }

    /// Largest outputs first: the fewest inputs keep the object small and its fee low. The small
    /// outputs this leaves behind are what continuous Ledger mining consolidates.
    fn select_inputs(
        &self,
        state: &ConsensusState,
        reserved_inputs: &BTreeSet<OutPoint>,
        required: Amount,
        max_inputs: usize,
        object: &str,
    ) -> Result<(Vec<(OutPoint, SigningKey)>, Amount)> {
        let keys = self.keyring();
        let mut available = state
            .utxos
            .iter()
            .filter(|(point, _)| !reserved_inputs.contains(*point))
            .filter_map(|(point, output)| {
                keys.get(&output.owner)
                    .map(|key| (point, output.value, key))
            })
            .collect::<Vec<_>>();
        let available_total = available.iter().try_fold(0_u64, |total, (_, value, _)| {
            total
                .checked_add(*value)
                .ok_or_else(|| anyhow::anyhow!("balance overflow"))
        })?;
        if available_total < required {
            bail!("insufficient available balance");
        }
        available.sort_unstable_by(
            |(left_point, left_value, _), (right_point, right_value, _)| {
                right_value
                    .cmp(left_value)
                    .then_with(|| left_point.cmp(right_point))
            },
        );
        let mut points = Vec::new();
        let mut total = 0_u64;
        for (point, value, key) in available {
            if total >= required {
                break;
            }
            if points.len() == max_inputs {
                bail!(
                    "{object} needs more than {max_inputs} wallet outputs, the most one can spend. \
                     The largest {max_inputs} hold {} IUNA: use a smaller amount, or let \
                     continuous Ledger mining consolidate small outputs first",
                    iuna_label(total)
                );
            }
            points.push((point.clone(), key.clone()));
            total += value;
        }
        Ok((points, total))
    }

    fn select_consolidating_inputs(
        &self,
        state: &ConsensusState,
        reserved_inputs: &BTreeSet<OutPoint>,
        required: Amount,
        max_inputs: usize,
    ) -> Result<(Vec<(OutPoint, SigningKey)>, Amount)> {
        let keys = self.keyring();
        let mut available = state
            .utxos
            .iter()
            .filter_map(|(point, output)| {
                (!reserved_inputs.contains(point))
                    .then(|| {
                        keys.get(&output.owner)
                            .map(|key| (point.clone(), output.value, key.clone()))
                    })
                    .flatten()
            })
            .collect::<Vec<_>>();
        available.sort_by(
            |(left_point, left_value, _), (right_point, right_value, _)| {
                left_value
                    .cmp(right_value)
                    .then_with(|| left_point.cmp(right_point))
            },
        );
        let available_total = available.iter().try_fold(0_u64, |total, (_, value, _)| {
            total
                .checked_add(*value)
                .ok_or_else(|| anyhow::anyhow!("balance overflow"))
        })?;
        if available_total < required {
            bail!("insufficient available balance");
        }

        // Preserve the largest coin as immediately spendable liquidity whenever the remaining
        // coins can fund the ticket. Automatic mining can then consolidate dust without locking
        // the wallet's entire balance while the ticket is pending.
        let fundable_without_largest = available.len() > 1
            && available[..available.len() - 1]
                .iter()
                .rev()
                .take(max_inputs)
                .map(|(_, value, _)| *value)
                .sum::<u64>()
                >= required;
        let protect_largest = fundable_without_largest;
        let candidate_count = available.len() - usize::from(protect_largest);
        let candidates = &available[..candidate_count];
        let mut selected = BTreeSet::new();
        let mut total = 0_u64;
        for (point, value, _) in candidates.iter().rev() {
            if selected.len() >= max_inputs {
                bail!("automatic Ledger ticket needs more than {max_inputs} inputs");
            }
            selected.insert(point.clone());
            total = total
                .checked_add(*value)
                .ok_or_else(|| anyhow::anyhow!("balance overflow"))?;
            if total >= required {
                break;
            }
        }
        if total < required {
            bail!("insufficient available balance");
        }

        for (point, value, _) in candidates {
            if selected.len() >= max_inputs || selected.contains(point) {
                continue;
            }
            // If the largest coin could not be protected, still leave one unreserved output when
            // possible instead of turning every wallet operation into a child of this ticket.
            if !protect_largest && selected.len() + 1 >= candidates.len() {
                break;
            }
            selected.insert(point.clone());
            total = total
                .checked_add(*value)
                .ok_or_else(|| anyhow::anyhow!("balance overflow"))?;
        }
        Ok((
            selected
                .into_iter()
                .map(|point| {
                    let key = available
                        .iter()
                        .find(|(candidate, _, _)| candidate == &point)
                        .expect("selected point came from available inputs")
                        .2
                        .clone();
                    (point, key)
                })
                .collect(),
            total,
        ))
    }

    fn child_key(&self, branch: u8, index: u32) -> SigningKey {
        let mut material = Vec::with_capacity(37);
        material.extend_from_slice(&self.signing_key.to_bytes());
        material.push(branch);
        material.extend_from_slice(&index.to_be_bytes());
        SigningKey::from_bytes(&tagged_hash(b"IUNA-WALLET-CHILD-v1", &material))
    }

    fn swap_signing_key(&self, payment_hash: &Hash) -> SigningKey {
        let mut material = Vec::with_capacity(64);
        material.extend_from_slice(&self.signing_key.to_bytes());
        material.extend_from_slice(payment_hash);
        SigningKey::from_bytes(&tagged_hash(b"IUNA-WALLET-SWAP-v1", &material))
    }

    fn keyring(&self) -> std::sync::RwLockReadGuard<'_, BTreeMap<Address, SigningKey>> {
        if self
            .key_cache
            .read()
            .expect("wallet key cache lock poisoned")
            .is_empty()
        {
            let mut keys = self
                .key_cache
                .write()
                .expect("wallet key cache lock poisoned");
            keys.insert(self.address(), self.signing_key.clone());
            for index in 0..WALLET_ADDRESS_SCAN_LIMIT {
                for branch in [RECEIVE_BRANCH, CHANGE_BRANCH] {
                    let key = self.child_key(branch, index);
                    keys.insert(
                        address_from_public_key(&key.verifying_key().to_bytes()),
                        key,
                    );
                }
            }
        }
        self.key_cache
            .read()
            .expect("wallet key cache lock poisoned")
    }

    fn key_for_public_key(&self, public_key: &PublicKey) -> Option<SigningKey> {
        self.keyring()
            .get(&address_from_public_key(public_key))
            .cloned()
    }

    /// A change key no output holds. Fresh indexes come first; once all of them have been used,
    /// the lowest index holding nothing is reused instead of refusing to make change. Reuse only
    /// costs privacy: a restored wallet still finds it, since it lies below the last used index.
    fn fresh_change_key(&self, state: &ConsensusState) -> Result<SigningKey> {
        let holds_nothing = |key: &SigningKey| {
            let address = address_from_public_key(&key.verifying_key().to_bytes());
            !state.utxos.values().any(|output| output.owner == address)
        };
        let mut index = self.change_cursor.load(Ordering::Relaxed);
        while index < WALLET_CHANGE_ADDRESS_LIMIT {
            let key = self.child_key(CHANGE_BRANCH, index);
            if holds_nothing(&key) {
                self.change_cursor
                    .store(index.saturating_add(1), Ordering::Relaxed);
                return Ok(key);
            }
            index = index.saturating_add(1);
        }
        self.change_cursor
            .store(WALLET_CHANGE_ADDRESS_LIMIT, Ordering::Relaxed);
        // One pass over the UTXO set, not one per index: this runs under the node lock.
        let owners = state
            .utxos
            .values()
            .map(|output| output.owner)
            .collect::<HashSet<_>>();
        let index = (0..WALLET_CHANGE_ADDRESS_LIMIT)
            .find(|index| !owners.contains(&self.change_address(*index)))
            .unwrap_or(0);
        Ok(self.child_key(CHANGE_BRANCH, index))
    }

    /// A change address is only consumed once its object reaches the mempool. Rejected
    /// submissions hand the index back, so retries cannot open a gap wider than the recovery
    /// gap limit and hide later change from a restored wallet.
    fn release_change_on_error<T>(&self, submit: impl FnOnce() -> Result<T>) -> Result<T> {
        let before = self.change_cursor.load(Ordering::Relaxed);
        let result = submit();
        if result.is_err() {
            self.change_cursor.store(before, Ordering::Relaxed);
        }
        result
    }

    /// Moves the cursor to the first change index past the ones the chain or the mempool use.
    /// An object that left the mempool unmined, evicted or dropped by a reorg, hands its index
    /// back, so unused indexes never pile up past the recovery gap limit.
    fn sync_change_cursor<R: ChainRepository>(&self, node: &mut Node<R>) {
        let pending = node.pending_output_owners();
        let mut taken = |index: u32| {
            let address = self.change_address(index);
            pending.contains(&address) || node.address_used(&address)
        };
        let mut index = self
            .change_cursor
            .load(Ordering::Relaxed)
            .min(WALLET_CHANGE_ADDRESS_LIMIT);
        while index > 0 && !taken(index - 1) {
            index -= 1;
        }
        while index < WALLET_CHANGE_ADDRESS_LIMIT && taken(index) {
            index += 1;
        }
        self.change_cursor.store(index, Ordering::Relaxed);
    }

    fn sign_with_key(&self, key: &SigningKey, message: &[u8]) -> [u8; 64] {
        key.sign(message).to_bytes()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::consensus::{
        Chain, GENESIS_MINER, HEARTBEAT_TARGET_INTERVAL_SECS, INITIAL_LEDGER_SUBSIDY,
        TRANSACTION_VERSION, WINNER_WINDOW, chain_params, minimum_ticket_budget, pinned_genesis,
    };

    #[derive(Clone, Default)]
    struct MemoryRepository(Arc<Mutex<Option<Chain>>>);

    impl ChainRepository for MemoryRepository {
        fn load(&self) -> Result<Option<Chain>> {
            Ok(self.0.lock().unwrap().clone())
        }

        fn save(&self, chain: &Chain) -> Result<()> {
            *self.0.lock().unwrap() = Some(chain.clone());
            Ok(())
        }
    }

    const GENESIS_SEED: [u8; 32] = [
        0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c,
        0xc4, 0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae,
        0x7f, 0x60,
    ];

    fn minimum_test_ticket_budget() -> u64 {
        minimum_ticket_budget(1, INITIAL_LEDGER_SUBSIDY).unwrap()
    }

    fn automatic_test_ticket_budget() -> u64 {
        minimum_ticket_budget(10, INITIAL_LEDGER_SUBSIDY).unwrap()
    }

    #[test]
    fn browser_and_node_wallets_derive_the_same_child_addresses() {
        let vector: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/vectors/browser_wallet_transaction.json"
        ))
        .unwrap();
        let wallet = Wallet::from_seed([0; 32]);
        let hex = |bytes: &[u8]| {
            bytes
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        assert_eq!(vector["address_hex"], hex(&wallet.address()));
        assert_eq!(
            vector["receive_0_address_hex"],
            hex(&wallet.receive_address(0))
        );
        assert_eq!(
            vector["change_0_address_hex"],
            hex(&wallet.change_address(0))
        );
    }

    #[test]
    fn builds_valid_ledger_transactions_and_mining_tickets() {
        let wallet = Wallet::from_seed(GENESIS_SEED);
        let (_, genesis) = pinned_genesis().unwrap();
        assert_eq!(wallet.public_key(), GENESIS_MINER);
        assert_eq!(wallet.address(), address_from_public_key(&GENESIS_MINER));
        assert_ne!(wallet.receive_address(0), wallet.change_address(0));

        let transaction = wallet
            .build_transaction(&genesis, &BTreeSet::new(), [91; 32], 10_000_000, 0)
            .unwrap();
        assert_eq!(
            validate_pending_transaction(&genesis, &transaction).unwrap(),
            0
        );
        assert_eq!(transaction.outputs[1].owner, wallet.change_address(0));

        let ticket = wallet
            .build_ticket(
                &genesis,
                &BTreeSet::new(),
                TicketParameters {
                    budget: minimum_test_ticket_budget(),
                    duration: 1,
                    fee: 1,
                    mining_public_key: [92; 32],
                    lottery_seed: [93; 32],
                },
            )
            .unwrap();
        assert_eq!(validate_pending_ticket(&genesis, &ticket).unwrap(), 1);
        assert_eq!(
            ticket.change.as_ref().unwrap().owner,
            wallet.change_address(1)
        );
    }

    #[test]
    fn swap_keys_follow_from_the_seed_and_the_payment_hash() {
        let wallet = Wallet::from_seed(GENESIS_SEED);
        let key = wallet.swap_key(&[1; 32]);
        assert_eq!(Wallet::from_seed(GENESIS_SEED).swap_key(&[1; 32]), key);
        assert_ne!(wallet.swap_key(&[2; 32]), key);
        assert_ne!(Wallet::from_seed([7; 32]).swap_key(&[1; 32]), key);
        assert!(
            !wallet
                .owned_addresses()
                .contains(&address_from_public_key(&key.public_key))
        );
    }

    #[test]
    fn htlc_spends_check_key_preimage_timeout_and_condition_first() {
        let wallet = Wallet::from_seed(GENESIS_SEED);
        let preimage = [3; 32];
        let payment_hash: Hash = Sha256::digest(preimage).into();
        let own = wallet.swap_key(&payment_hash);
        let other = KeyRef::ed25519([9; 32]);
        let condition = |recipient: &KeyRef| HtlcCondition {
            payment_hash,
            recipient: recipient.clone(),
            refund: own.clone(),
            timeout_height: 20,
        };
        let point = OutPoint {
            transaction_id: [4; 32],
            output_index: 0,
        };
        let state_at = |height: u64, condition: &HtlcCondition| {
            let (_, mut state) = pinned_genesis().unwrap();
            state.height = height;
            state.utxos.insert(
                point.clone(),
                Output {
                    owner: Condition::Htlc(condition.clone()).address(),
                    value: 1_000,
                },
            );
            state
        };
        let spend = |state: &ConsensusState, condition: &HtlcCondition, spend: HtlcSpend| {
            wallet
                .build_htlc_spend(state, &BTreeSet::new(), point.clone(), condition, spend, 10)
                .map_err(|error| error.to_string())
        };
        let claim = HtlcSpend::Claim { preimage };

        let ours = condition(&own);
        let state = state_at(10, &ours);
        let transaction = spend(&state, &ours, claim).unwrap();
        assert_eq!(validate_pending_transaction(&state, &transaction), Ok(10));
        assert_eq!(
            spend(&state, &ours, HtlcSpend::Claim { preimage: [0; 32] }).unwrap_err(),
            "the preimage does not match the HTLC's payment hash"
        );
        assert_eq!(
            spend(&state, &ours, HtlcSpend::Refund).unwrap_err(),
            "the HTLC can be refunded from Heartbeat 20 on"
        );
        assert!(spend(&state_at(20, &ours), &ours, HtlcSpend::Refund).is_ok());

        let theirs = condition(&other);
        let state = state_at(10, &theirs);
        assert_eq!(
            spend(&state, &theirs, claim).unwrap_err(),
            "this wallet does not hold the HTLC's recipient key"
        );
        assert_eq!(
            spend(&state, &ours, claim).unwrap_err(),
            "the HTLC condition does not match the output's owner"
        );
        let reserved = BTreeSet::from([point.clone()]);
        assert_eq!(
            wallet
                .build_htlc_spend(&state, &reserved, point.clone(), &theirs, claim, 10)
                .unwrap_err()
                .to_string(),
            "the HTLC output is already being spent by a pending transaction"
        );
    }

    #[test]
    fn spends_outputs_from_a_derived_receive_key() {
        let wallet = Wallet::from_seed(GENESIS_SEED);
        let (_, mut state) = pinned_genesis().unwrap();
        state.utxos.clear();
        state.utxos.insert(
            OutPoint {
                transaction_id: [44; 32],
                output_index: 0,
            },
            Output {
                owner: wallet.receive_address(0),
                value: 1_000_000,
            },
        );
        let transaction = wallet
            .build_transaction(&state, &BTreeSet::new(), [45; 32], 800_000, 1)
            .unwrap();
        assert_eq!(transaction.inputs[0].owner(), wallet.receive_address(0));
        assert_eq!(validate_pending_transaction(&state, &transaction), Ok(1));
    }

    fn state_with_outputs(wallet: &Wallet, values: &[Amount]) -> ConsensusState {
        let (_, mut state) = pinned_genesis().unwrap();
        state.utxos.clear();
        for (index, value) in values.iter().enumerate() {
            state.utxos.insert(
                OutPoint {
                    transaction_id: [7; 32],
                    output_index: u32::try_from(index).unwrap(),
                },
                Output {
                    owner: wallet.address(),
                    value: *value,
                },
            );
        }
        state
    }

    #[test]
    fn size_estimates_match_the_canonical_encoding() {
        let wallet = Wallet::from_seed(GENESIS_SEED);
        let mut state = state_with_outputs(&wallet, &[400_000, 300_000, 200_000]);
        state.height = chain_params().transaction_v4_height + WINNER_WINDOW;
        let exact = wallet
            .build_transaction(&state, &BTreeSet::new(), [45; 32], 899_999, 1)
            .unwrap();
        assert_eq!(exact.version, TRANSACTION_VERSION);
        assert_eq!(exact.canonical_size(), transaction_size(3, 1));
        let with_change = wallet
            .build_transaction(&state, &BTreeSet::new(), [45; 32], 500_000, 1)
            .unwrap();
        assert_eq!(with_change.canonical_size(), transaction_size(2, 2));
        // Before activation the smaller version 3 encoding stays within the estimate.
        state.height = 0;
        let old = wallet
            .build_transaction(&state, &BTreeSet::new(), [45; 32], 899_999, 1)
            .unwrap();
        assert_eq!(old.version, PROTOCOL_VERSION);
        assert_eq!(
            old.canonical_size() + 3 * (LEDGER_INPUT_BYTES - SIGNED_INPUT_BYTES),
            transaction_size(3, 1)
        );

        let budget = minimum_test_ticket_budget();
        let state = state_with_outputs(&wallet, &[budget, budget]);
        let ticket = wallet
            .build_ticket(
                &state,
                &BTreeSet::new(),
                TicketParameters {
                    budget: budget + 1,
                    duration: 1,
                    fee: 1,
                    mining_public_key: [95; 32],
                    lottery_seed: [96; 32],
                },
            )
            .unwrap();
        assert!(ticket.change.is_some());
        assert_eq!(ticket.canonical_size(), ticket_size(2));
    }

    #[test]
    fn input_limits_keep_objects_mineable() {
        for outputs in [1, 2] {
            let inputs = max_transaction_inputs(outputs);
            assert!(transaction_size(inputs, outputs) <= MAX_LEDGER_TRANSACTION_BYTES);
            assert!(transaction_size(inputs + 1, outputs) > MAX_LEDGER_TRANSACTION_BYTES);
        }
        let inputs = max_ticket_inputs();
        assert!(ticket_size(inputs) <= MAX_TICKET_BYTES);
        assert!(ticket_size(inputs + 1) > MAX_TICKET_BYTES);
        assert!(AUTOMATIC_TICKET_MAX_INPUTS <= inputs);
    }

    #[test]
    fn transfers_spend_the_largest_outputs_first() {
        let wallet = Wallet::from_seed(GENESIS_SEED);
        let state = state_with_outputs(&wallet, &[50_000, 1_000_000, 70_000, 600_000]);
        let transaction = wallet
            .build_transaction(&state, &BTreeSet::new(), [45; 32], 1_200_000, 1)
            .unwrap();
        let spent = transaction
            .inputs
            .iter()
            .map(|input| state.utxos[&input.previous_output].value)
            .collect::<Vec<_>>();
        assert_eq!(spent, [1_000_000, 600_000]);
    }

    #[test]
    fn change_too_small_to_relay_takes_another_input_or_needs_a_higher_fee() {
        let wallet = Wallet::from_seed(GENESIS_SEED);
        let build = |values: &[Amount], amount, fee, raise_fee| {
            let state = state_with_outputs(&wallet, values);
            let payment = Output {
                owner: [45; 32],
                value: amount,
            };
            wallet
                .build_payment(
                    &state,
                    &BTreeSet::new(),
                    &[payment],
                    fee,
                    raise_fee,
                    "This transfer",
                )
                .map(|transaction| {
                    let outputs = transaction.outputs.iter().map(|output| output.value);
                    (
                        outputs.collect::<Vec<_>>(),
                        validate_pending_transaction(&state, &transaction).unwrap(),
                    )
                })
        };

        assert_eq!(
            build(&[1_000_000, 500_000], 950_000, 1, false).unwrap(),
            (vec![950_000, 549_999], 1)
        );
        // Nobody pays more than the fee they agreed to, and the fee the error names works.
        let error = build(&[1_000_000], 950_000, 1, false).unwrap_err();
        assert!(format!("{error:#}").contains("needs a fee of 0.0005 IUNA"));
        for (fee, raise_fee) in [(50_000, false), (1, true)] {
            assert_eq!(
                build(&[1_000_000], 950_000, fee, raise_fee).unwrap(),
                (vec![950_000], 50_000)
            );
        }
        // The seventh input takes a fee of 2 units.
        let error = build(&[1_000_000; 7], 5_950_000, 1, true).unwrap_err();
        assert!(format!("{error:#}").contains("fee of at least 0.00000002 IUNA"));
        // Exactly the minimum is fine, and so is less when nothing comes back.
        assert_eq!(
            build(&[200_001], 100_000, 1, false).unwrap(),
            (vec![100_000, 100_000], 1)
        );
        assert_eq!(build(&[10], 9, 1, false).unwrap(), (vec![9], 1));
        let error = build(&[1_000_000], 99_999, 1, true).unwrap_err();
        assert!(format!("{error:#}").contains("at least 0.001 IUNA"));
    }

    #[test]
    fn transfers_needing_too_many_inputs_explain_the_limit() {
        let wallet = Wallet::from_seed(GENESIS_SEED);
        let count = max_transfer_inputs() + 1;
        let state = state_with_outputs(&wallet, &vec![UNITS_PER_IUNA; count]);
        let error = wallet
            .build_transaction(
                &state,
                &BTreeSet::new(),
                [45; 32],
                UNITS_PER_IUNA * count as u64 - 1,
                1,
            )
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!(
                "more than {} wallet outputs",
                max_transfer_inputs()
            )),
            "{error}"
        );
        assert!(
            error.contains(&format!("hold {} IUNA", count - 1)),
            "{error}"
        );
    }

    #[test]
    fn transfer_limit_counts_the_largest_outputs_one_transaction_holds() {
        let limit = TransferLimit::from_values(vec![3, 9, 4]);
        assert_eq!(
            limit,
            TransferLimit {
                inputs: 3,
                value: 16,
                minimum_fee: 1,
            }
        );
        let many = max_transfer_inputs() + 10;
        let mut values = vec![1; many];
        values[0] = 1_000;
        let limit = TransferLimit::from_values(values);
        assert_eq!(limit.inputs, max_transfer_inputs());
        assert_eq!(limit.value, 1_000 + max_transfer_inputs() as u64 - 1);
        assert_eq!(
            limit.minimum_fee,
            minimum_relay_fee(transaction_size(limit.inputs, 1))
        );
        assert_eq!(
            TransferLimit::from_values(Vec::new()),
            TransferLimit::default()
        );

        // "Max" sends the limit minus its fee: every counted input, and no change.
        let wallet = Wallet::from_seed(GENESIS_SEED);
        let state = state_with_outputs(&wallet, &[3, 9, 4]);
        let limit = TransferLimit::from_values(vec![3, 9, 4]);
        let transaction = wallet
            .build_transaction(
                &state,
                &BTreeSet::new(),
                [45; 32],
                limit.value - limit.minimum_fee,
                limit.minimum_fee,
            )
            .unwrap();
        assert_eq!(transaction.inputs.len(), limit.inputs);
        assert_eq!(transaction.outputs.len(), 1);
    }

    #[test]
    fn amounts_in_messages_read_as_iuna() {
        assert_eq!(iuna_label(0), "0");
        assert_eq!(iuna_label(UNITS_PER_IUNA * 12), "12");
        assert_eq!(iuna_label(150_000_001), "1.50000001");
        assert_eq!(iuna_label(1_000), "0.00001");
    }

    #[test]
    fn automatic_tickets_consolidate_dust_but_preserve_the_largest_liquid_output() {
        let wallet = Wallet::from_seed(GENESIS_SEED);
        let (_, mut state) = pinned_genesis().unwrap();
        let budget = automatic_test_ticket_budget();
        let required = budget + 1;
        state.utxos.clear();
        let output = |value| Output {
            owner: wallet.address(),
            value,
        };
        state.utxos.insert(
            OutPoint {
                transaction_id: [0; 32],
                output_index: 0,
            },
            output(required),
        );
        for (index, value) in [1, 2, 3, 4].into_iter().enumerate() {
            state.utxos.insert(
                OutPoint {
                    transaction_id: [u8::try_from(index + 1).unwrap(); 32],
                    output_index: 0,
                },
                output(value),
            );
        }
        let largest = OutPoint {
            transaction_id: [9; 32],
            output_index: 0,
        };
        state
            .utxos
            .insert(largest.clone(), output(required.saturating_mul(2)));
        let parameters = TicketParameters {
            budget,
            duration: 10,
            fee: 1,
            mining_public_key: wallet.public_key(),
            lottery_seed: [42; 32],
        };

        let manual = wallet
            .build_ticket(&state, &BTreeSet::new(), parameters.clone())
            .unwrap();
        assert_eq!(manual.inputs.len(), 1);

        let automatic = wallet
            .build_consolidating_ticket(&state, &BTreeSet::new(), parameters)
            .unwrap();
        assert_eq!(automatic.inputs.len(), 5);
        assert!(
            automatic
                .inputs
                .iter()
                .all(|input| input.previous_output != largest)
        );
        assert_eq!(automatic.change.as_ref().unwrap().value, 10);
        assert_eq!(automatic.change.as_ref().unwrap().owner, wallet.address());
        assert_eq!(validate_pending_ticket(&state, &automatic).unwrap(), 1);
    }

    #[test]
    fn automatic_tickets_do_not_consume_rotating_change_addresses() {
        let wallet = Wallet::from_seed(GENESIS_SEED);
        let (_, state) = pinned_genesis().unwrap();
        let parameters = TicketParameters {
            budget: automatic_test_ticket_budget(),
            duration: 10,
            fee: 1,
            mining_public_key: wallet.public_key(),
            lottery_seed: [42; 32],
        };

        for _ in 0..2 {
            let ticket = wallet
                .build_consolidating_ticket(&state, &BTreeSet::new(), parameters.clone())
                .unwrap();
            assert_eq!(ticket.change.as_ref().unwrap().owner, wallet.address());
        }

        let transaction = wallet
            .build_transaction(&state, &BTreeSet::new(), [91; 32], 10_000_000, 0)
            .unwrap();
        assert_eq!(transaction.outputs[1].owner, wallet.change_address(0));
    }

    #[test]
    fn automatic_ticket_consolidation_is_bounded() {
        let wallet = Wallet::from_seed(GENESIS_SEED);
        let (_, mut state) = pinned_genesis().unwrap();
        let budget = automatic_test_ticket_budget();
        let required = budget + 1;
        state.utxos.clear();
        for index in 0_u8..40 {
            state.utxos.insert(
                OutPoint {
                    transaction_id: [index; 32],
                    output_index: 0,
                },
                Output {
                    owner: wallet.address(),
                    value: required,
                },
            );
        }
        assert_eq!(
            wallet
                .maximum_consolidating_ticket_budget(&state, &BTreeSet::new(), 1)
                .unwrap(),
            required * AUTOMATIC_TICKET_MAX_INPUTS as u64 - 1
        );
        let ticket = wallet
            .build_consolidating_ticket(
                &state,
                &BTreeSet::new(),
                TicketParameters {
                    budget,
                    duration: 10,
                    fee: 1,
                    mining_public_key: wallet.public_key(),
                    lottery_seed: [43; 32],
                },
            )
            .unwrap();

        assert_eq!(ticket.inputs.len(), AUTOMATIC_TICKET_MAX_INPUTS);
        assert!(ticket.canonical_size() < crate::consensus::MAX_HEARTBEAT_BLOCK_BYTES);
    }

    #[test]
    fn reserved_inputs_are_not_selected_twice() {
        let wallet = Wallet::from_seed(GENESIS_SEED);
        let (_, genesis) = pinned_genesis().unwrap();
        let reserved = genesis.utxos.keys().cloned().collect();

        assert!(
            wallet
                .build_transaction(&genesis, &reserved, [94; 32], 1, 0)
                .is_err()
        );
        assert!(
            wallet
                .build_ticket(
                    &genesis,
                    &reserved,
                    TicketParameters {
                        budget: minimum_test_ticket_budget(),
                        duration: 1,
                        fee: 1,
                        mining_public_key: [95; 32],
                        lottery_seed: [96; 32],
                    },
                )
                .is_err()
        );
    }

    #[test]
    fn application_commands_build_reserve_and_submit_wallet_objects() {
        let wallet = Wallet::from_seed(GENESIS_SEED);
        let mut transaction_node = Node::open(MemoryRepository::default()).unwrap();
        let receipt = wallet
            .submit_transaction(&mut transaction_node, [97; 32], 10_000_000, 7)
            .unwrap();
        assert_eq!(receipt.fee, 7);
        assert!(transaction_node.has_pending_transaction(&receipt.id));
        assert_eq!(transaction_node.reserved_inputs().len(), 1);

        let mut ticket_node = Node::open(MemoryRepository::default()).unwrap();
        let receipt = wallet
            .submit_ticket(
                &mut ticket_node,
                TicketParameters {
                    budget: minimum_test_ticket_budget(),
                    duration: 1,
                    fee: 3,
                    mining_public_key: [98; 32],
                    lottery_seed: [99; 32],
                },
            )
            .unwrap();
        assert_eq!(receipt.fee, 3);
        assert!(ticket_node.has_pending_ticket(&receipt.id));
        assert_eq!(ticket_node.reserved_inputs().len(), 1);
    }

    #[test]
    fn rejected_submissions_do_not_consume_change_addresses() {
        let wallet = Wallet::from_seed(GENESIS_SEED);
        let mut node = Node::open(MemoryRepository::default()).unwrap();
        for _ in 0..3 {
            assert!(
                wallet
                    .submit_transaction(&mut node, [97; 32], 10_000_000, 0)
                    .is_err()
            );
        }
        let receipt = wallet
            .submit_transaction(&mut node, [97; 32], 10_000_000, 7)
            .unwrap();
        let transaction = node
            .pending_transactions()
            .into_iter()
            .find(|transaction| transaction.id() == receipt.id)
            .unwrap();
        assert_eq!(transaction.outputs[1].owner, wallet.change_address(0));
    }

    #[test]
    fn change_left_unmined_hands_its_index_back() {
        let wallet = Wallet::from_seed(GENESIS_SEED);
        let repository = MemoryRepository::default();
        let mut node = Node::open(repository.clone()).unwrap();
        let change_owner = |node: &Node<MemoryRepository>, id: Hash| {
            node.pending_transaction(&id).unwrap().outputs[1].owner
        };
        let first = wallet
            .submit_transaction(&mut node, [97; 32], 10_000_000, 7)
            .unwrap();
        assert_eq!(change_owner(&node, first.id), wallet.change_address(0));

        // A restart drops the mempool, as an eviction would: index 0 was never used on chain.
        let mut node = Node::open(repository).unwrap();
        let second = wallet
            .submit_transaction(&mut node, [97; 32], 10_000_000, 7)
            .unwrap();
        assert_eq!(change_owner(&node, second.id), wallet.change_address(0));
        // While that one is pending, its index stays taken.
        wallet.sync_change_cursor(&mut node);
        assert_eq!(wallet.change_cursor.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn change_reuses_an_empty_address_once_every_index_was_used() {
        let wallet = Wallet::from_seed(GENESIS_SEED);
        let (_, genesis) = pinned_genesis().unwrap();
        wallet
            .change_cursor
            .store(WALLET_CHANGE_ADDRESS_LIMIT - 1, Ordering::Relaxed);
        let change_owner = |state: &ConsensusState| {
            wallet
                .build_transaction(state, &BTreeSet::new(), [91; 32], 10_000_000, 0)
                .unwrap()
                .outputs[1]
                .owner
        };

        assert_eq!(
            change_owner(&genesis),
            wallet.change_address(WALLET_CHANGE_ADDRESS_LIMIT - 1)
        );
        // Every fresh index is used now, so the lowest empty one comes back.
        assert_eq!(change_owner(&genesis), wallet.change_address(0));
        let mut holding = genesis.clone();
        let outpoint = holding.utxos.keys().next().unwrap().clone();
        holding.utxos.insert(
            OutPoint {
                output_index: outpoint.output_index + 1,
                ..outpoint
            },
            Output {
                owner: wallet.change_address(0),
                value: 1,
            },
        );
        assert_eq!(change_owner(&holding), wallet.change_address(1));
    }

    /// A node whose genesis wallet holds one output per mined block next to its main one. Each of
    /// them funds a small ticket on its own. Returns the tip timestamp too.
    fn node_with_small_outputs() -> (Wallet, Node<MemoryRepository>, u64) {
        static CHAIN: std::sync::OnceLock<Chain> = std::sync::OnceLock::new();
        let wallet = Wallet::from_seed(GENESIS_SEED);
        let chain = CHAIN.get_or_init(|| {
            let mut node = Node::open(MemoryRepository::default()).unwrap();
            let duration = 200;
            let minimum = minimum_ticket_budget(duration, INITIAL_LEDGER_SUBSIDY).unwrap();
            wallet
                .submit_ticket(
                    &mut node,
                    TicketParameters {
                        budget: 2 * minimum,
                        duration,
                        fee: 1,
                        mining_public_key: [9; 32],
                        lottery_seed: [10; 32],
                    },
                )
                .unwrap();
            for height in 1..=160 {
                node.mine_next(
                    chain_params().genesis_timestamp + height * HEARTBEAT_TARGET_INTERVAL_SECS,
                    GENESIS_MINER,
                )
                .unwrap();
            }
            node.chain().clone()
        });
        let repository = MemoryRepository(Arc::new(Mutex::new(Some(chain.clone()))));
        let node = Node::open(repository).unwrap();
        let timestamp = node.chain().tip().tip_timestamp;
        (wallet, node, timestamp)
    }

    /// A ticket with so many inputs that no other ticket fits next to it in a Heartbeat.
    fn block_filling_ticket(
        wallet: &Wallet,
        node: &Node<MemoryRepository>,
        fee: Amount,
    ) -> TicketTransaction {
        let state = node.chain().tip();
        let mut outputs = state
            .utxos
            .iter()
            .filter(|(point, output)| {
                !node.is_input_reserved(point) && output.owner == wallet.address()
            })
            .collect::<Vec<_>>();
        outputs.sort_by_key(|(_, output)| output.value);
        let largest = outputs.pop().unwrap();
        outputs.truncate(max_ticket_inputs());
        assert_eq!(outputs.len(), max_ticket_inputs());
        let budget = minimum_test_ticket_budget();
        let sum = |outputs: &[(&OutPoint, &Output)]| {
            outputs.iter().map(|(_, output)| output.value).sum::<u64>()
        };
        if sum(&outputs) <= budget + fee {
            outputs[0] = largest;
        }
        let total = sum(&outputs);
        let mut ticket = TicketTransaction {
            version: PROTOCOL_VERSION,
            inputs: outputs
                .into_iter()
                .map(|(point, _)| TicketInput {
                    previous_output: point.clone(),
                    public_key: wallet.public_key(),
                    signature: Vec::new(),
                })
                .collect(),
            budget,
            duration: 1,
            mining_public_key: [11; 32],
            lottery_seed: [12; 32],
            change: Some(Output {
                owner: wallet.address(),
                value: total - budget - fee,
            }),
        };
        wallet.sign_ticket(state, &mut ticket).unwrap();
        ticket
    }

    fn submit_automatic(wallet: &Wallet, node: &mut Node<MemoryRepository>) -> SubmissionReceipt {
        let budget = automatic_test_ticket_budget();
        wallet
            .submit_automatic_ticket(node, budget, budget, [13; 32])
            .unwrap()
    }

    fn mined_ticket_ids(node: &mut Node<MemoryRepository>, timestamp: u64) -> Vec<Hash> {
        node.mine_next(timestamp + HEARTBEAT_TARGET_INTERVAL_SECS, GENESIS_MINER)
            .unwrap()
            .tickets
            .iter()
            .map(TicketTransaction::id)
            .collect()
    }

    #[test]
    fn a_block_filling_ticket_does_not_displace_small_ones_by_absolute_fee() {
        let (wallet, mut node, timestamp) = node_with_small_outputs();
        let large = block_filling_ticket(&wallet, &node, 2);
        node.submit_ticket(large).unwrap();
        let small = wallet
            .submit_ticket(
                &mut node,
                TicketParameters {
                    budget: minimum_test_ticket_budget(),
                    duration: 1,
                    fee: 1,
                    mining_public_key: wallet.public_key(),
                    lottery_seed: [14; 32],
                },
            )
            .unwrap();

        assert_eq!(mined_ticket_ids(&mut node, timestamp), [small.id]);
    }

    #[test]
    fn an_automatic_ticket_pays_only_what_the_next_heartbeat_takes() {
        let (wallet, mut node, timestamp) = node_with_small_outputs();
        assert_eq!(node.ticket_space(None).fee_for(MAX_TICKET_BYTES), 1);

        node.submit_ticket(block_filling_ticket(&wallet, &node, 100_000))
            .unwrap();
        let receipt = submit_automatic(&wallet, &mut node);
        let size = node.pending_ticket(&receipt.id).unwrap().canonical_size();
        assert_eq!(size, ticket_size(1));
        assert!(receipt.fee > 1);
        assert!(receipt.fee <= 100_000 * size as u64 / 15_000);
        assert_eq!(
            node.pending_ticket(&receipt.id).unwrap().budget,
            automatic_test_ticket_budget()
        );
        assert_eq!(mined_ticket_ids(&mut node, timestamp), [receipt.id]);
    }

    #[test]
    fn an_outbid_automatic_ticket_raises_its_fee_and_is_mined() {
        let (wallet, mut node, timestamp) = node_with_small_outputs();
        let minimum = automatic_test_ticket_budget();
        let first = submit_automatic(&wallet, &mut node);
        let first_size = node.pending_ticket(&first.id).unwrap().canonical_size();
        // Nothing outbids it yet.
        assert_eq!(
            wallet
                .raise_ticket_fee(&mut node, &first.id, minimum)
                .unwrap(),
            None
        );

        node.submit_ticket(block_filling_ticket(&wallet, &node, 100_000))
            .unwrap();
        let raised = wallet
            .raise_ticket_fee(&mut node, &first.id, minimum)
            .unwrap()
            .unwrap();
        assert!(raised.fee >= 2 * first.fee);
        assert!(node.pending_ticket(&raised.id).unwrap().canonical_size() < first_size);
        assert!(!node.has_pending_ticket(&first.id));
        assert_eq!(node.pending_ticket(&raised.id).unwrap().budget, minimum);
        assert_eq!(node.pending_ticket_count(), 2);
        assert_eq!(
            wallet
                .raise_ticket_fee(&mut node, &raised.id, minimum)
                .unwrap(),
            None
        );
        assert_eq!(mined_ticket_ids(&mut node, timestamp), [raised.id]);
    }

    #[test]
    fn a_ticket_stays_as_it_is_when_a_raise_costs_too_much() {
        let (wallet, mut node, _) = node_with_small_outputs();
        let minimum = automatic_test_ticket_budget();
        let first = submit_automatic(&wallet, &mut node);
        node.submit_ticket(block_filling_ticket(&wallet, &node, 11 * minimum))
            .unwrap();
        assert!(node.ticket_space(Some(&first.id)).fee_for(ticket_size(10)) > minimum);

        reserve_main_output(&wallet, &mut node);
        assert_eq!(
            wallet
                .raise_ticket_fee(&mut node, &first.id, minimum)
                .unwrap(),
            None
        );
        assert!(node.has_pending_ticket(&first.id));
    }

    #[test]
    fn a_pending_ticket_is_only_replaced_by_its_owner_for_twice_the_fee() {
        let wallet = Wallet::from_seed(GENESIS_SEED);
        let mut node = Node::open(MemoryRepository::default()).unwrap();
        let ticket = |node: &Node<MemoryRepository>, fee| {
            wallet
                .build_ticket(
                    node.chain().tip(),
                    &BTreeSet::new(),
                    TicketParameters {
                        budget: minimum_test_ticket_budget(),
                        duration: 1,
                        fee,
                        mining_public_key: wallet.public_key(),
                        lottery_seed: [15; 32],
                    },
                )
                .unwrap()
        };
        let first = ticket(&node, 10);
        node.submit_ticket(first.clone()).unwrap();
        let reserved = node.reserved_inputs();
        assert!(node.submit_ticket(ticket(&node, 19)).is_err());

        let mut unsigned = ticket(&node, 20);
        unsigned.inputs[0].signature[0] ^= 1;
        assert!(node.submit_ticket(unsigned).is_err());
        assert!(node.has_pending_ticket(&first.id()));

        let second = ticket(&node, 20);
        assert_eq!(node.submit_ticket(second.clone()).unwrap(), 20);
        assert_eq!(node.pending_ticket_count(), 1);
        assert!(node.has_pending_ticket(&second.id()));
        assert_eq!(node.reserved_inputs(), reserved);

        // A Ledger transaction's inputs stay out of reach, whatever the ticket pays.
        let mut node = Node::open(MemoryRepository::default()).unwrap();
        wallet
            .submit_transaction(&mut node, [16; 32], 1_000_000, 1)
            .unwrap();
        assert!(node.submit_ticket(ticket(&node, 1_000)).is_err());
        assert_eq!(node.pending_ticket_count(), 0);
    }

    #[test]
    fn a_ticket_someone_else_funds_for_this_mining_key_is_not_ours() {
        let payer = Wallet::from_seed(GENESIS_SEED);
        let miner = Wallet::from_seed([17; 32]);
        let state = state_with_outputs(&payer, &[UNITS_PER_IUNA]);
        let ticket = payer
            .build_ticket(
                &state,
                &BTreeSet::new(),
                TicketParameters {
                    budget: minimum_test_ticket_budget(),
                    duration: 1,
                    fee: 1,
                    mining_public_key: miner.public_key(),
                    lottery_seed: [18; 32],
                },
            )
            .unwrap();

        assert!(!miner.funds_ticket(&ticket));
        assert!(payer.funds_ticket(&ticket));
    }

    /// Plans with coins of these values; every ticket byte costs `rate` units.
    fn plan(
        values: &[Amount],
        required: Option<Amount>,
        budget: Amount,
        minimum_budget: Amount,
        rate: Amount,
    ) -> Option<(Vec<Amount>, Amount, Amount)> {
        let coin = |value: Amount| Coin {
            point: OutPoint {
                transaction_id: [1; 32],
                output_index: 0,
            },
            value,
            key: SigningKey::from_bytes(&GENESIS_SEED),
        };
        plan_contested_ticket(
            values.iter().copied().map(coin).collect(),
            required.map(coin),
            budget,
            minimum_budget,
            |size| rate * size as Amount,
        )
        .map(|plan| {
            assert!(plan.fee <= plan.budget);
            assert!(plan.budget + plan.fee <= plan.total);
            assert_eq!(plan.fee, rate * ticket_size(plan.coins.len()) as Amount);
            let values = plan.coins.iter().map(|coin| coin.value).collect();
            (values, plan.budget, plan.fee)
        })
    }

    #[test]
    fn a_contested_ticket_gets_the_highest_budget_its_coins_can_pay() {
        let one = ticket_size(1) as Amount;
        // One of two sufficient coins: the largest stays free.
        assert_eq!(
            plan(&[100_000, 9_000], None, 5_000, 1_000, 1),
            Some((vec![9_000], 5_000, one))
        );
        // The smaller coin would cut the budget, so the largest is spent.
        assert_eq!(
            plan(&[100_000, 4_000], None, 5_000, 1_000, 1),
            Some((vec![100_000], 5_000, one))
        );
        // Dust costs more space than it is worth, even though the budget then falls short.
        let mut dusty = vec![5_000];
        dusty.extend([1; 31]);
        assert_eq!(
            plan(&dusty, None, 5_000, 1_000, 1),
            Some((vec![5_000], 5_000 - one, one))
        );
        // Inputs that pay for their own space are added.
        let (coins, budget, _) = plan(&[2_000, 2_000, 2_000], None, 5_000, 1_000, 1).unwrap();
        assert_eq!((coins.len(), budget), (3, 5_000));
    }

    #[test]
    fn a_contested_ticket_never_pays_more_fee_than_budget() {
        let one = ticket_size(1) as Amount;
        assert!(plan(&[one * 100], None, one * 10, 1, 10).is_some());
        assert!(plan(&[one * 100], None, one * 10, 1, 11).is_none());
        // The balance covers fee and minimum, but only with a fee above the budget.
        assert!(plan(&[one * 15], None, one * 10, 1, 8).is_none());
        assert!(plan(&[], None, 1, 1, 1).is_none());
    }

    #[test]
    fn a_raised_ticket_can_draw_on_coins_the_old_one_left_out() {
        let two = ticket_size(2) as Amount;
        assert_eq!(
            plan(&[100_000], Some(1_001), 1_000, 1_000, 1),
            Some((vec![1_001, 100_000], 1_000, two))
        );
        assert!(plan(&[], Some(1_001), 1_000, 1_000, 1).is_none());
    }

    #[test]
    fn automatic_tickets_are_recognised_without_remembering_them() {
        let (wallet, mut node, _) = node_with_small_outputs();
        let manual = wallet
            .submit_ticket(
                &mut node,
                TicketParameters {
                    budget: automatic_test_ticket_budget(),
                    duration: 10,
                    fee: 1,
                    mining_public_key: wallet.public_key(),
                    lottery_seed: [14; 32],
                },
            )
            .unwrap();
        let automatic = submit_automatic(&wallet, &mut node);

        assert!(!wallet.is_automatic_ticket(node.pending_ticket(&manual.id).unwrap()));
        assert!(wallet.is_automatic_ticket(node.pending_ticket(&automatic.id).unwrap()));
        let mut whole_balance = node.pending_ticket(&automatic.id).unwrap().clone();
        whole_balance.change = None;
        assert!(wallet.is_automatic_ticket(&whole_balance));
        assert!(
            !Wallet::from_seed([17; 32])
                .is_automatic_ticket(node.pending_ticket(&automatic.id).unwrap())
        );
    }

    /// Leaves the wallet only small outputs, which cannot pay for contested space.
    fn reserve_main_output(wallet: &Wallet, node: &mut Node<MemoryRepository>) {
        wallet
            .submit_transaction(node, [19; 32], UNITS_PER_IUNA / 10, 1)
            .unwrap();
    }

    #[test]
    fn an_automatic_ticket_waits_at_the_minimum_fee_when_space_costs_too_much() {
        let (wallet, mut node, _) = node_with_small_outputs();
        let fee = 11 * automatic_test_ticket_budget();
        node.submit_ticket(block_filling_ticket(&wallet, &node, fee))
            .unwrap();
        reserve_main_output(&wallet, &mut node);

        assert_eq!(submit_automatic(&wallet, &mut node).fee, 1);
    }
}
