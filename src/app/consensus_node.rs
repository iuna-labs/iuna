//! Application ports for the IUNA consensus domain.

use std::{
    cmp::{Ordering as RateOrdering, Reverse},
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64},
    },
};

use anyhow::{Context, Result, bail};

use crate::consensus::{
    Address, Amount, CandidateHeader, Chain, ConsensusError, ConsensusState, Hash, HeartbeatBlock,
    InclusionWinners, MAX_HEARTBEAT_BLOCK_BYTES, MAX_LEDGER_SIDECAR_BYTES, OutPoint, Output,
    PROTOCOL_VERSION, PublicKey, RewardShare, Sidecar, TicketTransaction, Transaction, Winner,
    Witness, address_from_public_key, child_template_with_payouts, inclusion_winners, merkle_root,
    mine_child, mine_child_until, mine_child_until_counted, mine_child_with_workers, ticket_fee,
    tracked_ticket_capacity, validate_pending_candidate_with, validate_pending_ticket,
    validate_pending_tickets, validate_pending_transaction, validate_pending_transactions_at,
};

/// Where an HTLC output stands, as swap software needs to know it. A claim reveals its preimage,
/// already while it waits in the mempool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HtlcStatus {
    Unspent {
        owner: Address,
        value: u64,
    },
    /// Created by a transaction that still waits in this node's mempool.
    LockPending {
        owner: Address,
        value: u64,
    },
    /// Spent by a transaction that waits in this node's mempool.
    Pending {
        transaction_id: Hash,
        witness: Witness,
    },
    /// Spent on the active chain by the sidecar of the Heartbeat block at `heartbeat_height`.
    Spent {
        transaction_id: Hash,
        heartbeat_height: u64,
        witness: Witness,
    },
    /// Neither unspent nor spent in a block from the searched height on.
    NotFound,
}

const MAX_PENDING_LEDGER_TRANSACTIONS: usize = 10_000;
/// The pool's canonical bytes, 64 full Ledger blocks. Without it the count alone let a pool of
/// block-sized transactions reach about 5 GiB, which is cloned and saved under the node lock.
const MAX_PENDING_LEDGER_BYTES: usize = 64 * MAX_LEDGER_SIDECAR_BYTES;
/// Mempool relay policy, not consensus: one unit per started 1,000 canonical bytes, so a typical
/// transaction needs at least 1 unit and free transactions cannot fill the mempool.
pub const MIN_RELAY_FEE_PER_KB: u64 = 1;
/// Mempool relay policy, not consensus: the least each output of a transaction with more than one
/// output may hold, 0.001 IUNA. Every node keeps each unspent output in memory, so splitting a
/// balance into countless tiny ones must tie up a real amount. A single output is exempt: it adds
/// nothing to the inputs it replaces, and this way any output can be spent, HTLCs included.
pub const MIN_RELAY_OUTPUT_VALUE: Amount = 100_000;
const MAX_PENDING_TICKETS: usize = 4_096;
const MAX_PENDING_CANDIDATES: usize = 256;
/// How many times the fee of the pending tickets it replaces a ticket must pay. Doubling bounds how
/// often one input can make every node check and relay another ticket.
pub const TICKET_REPLACEMENT_FEE_FACTOR: u64 = 2;
// Header encoding is currently below 256 bytes. Reserving twice that amount keeps mempool policy
// independent of future non-consensus header fields while `mine_child` remains the exact check.
const HEARTBEAT_TEMPLATE_OVERHEAD_BYTES: usize = 512;
// The signed candidate header is also below 256 bytes; the same margin applies to Ledger blocks.
const LEDGER_TEMPLATE_OVERHEAD_BYTES: usize = 512;
/// Largest Ledger transaction a block template can still hold next to the candidate header, the
/// transaction count and its own length prefix. A larger one would wait in the mempool forever.
pub const MAX_LEDGER_TRANSACTION_BYTES: usize =
    MAX_LEDGER_SIDECAR_BYTES - LEDGER_TEMPLATE_OVERHEAD_BYTES - 2 * std::mem::size_of::<u32>();
/// Bytes a Heartbeat template has for its encoded tickets, their count included.
const TICKET_TEMPLATE_BYTES: usize = MAX_HEARTBEAT_BLOCK_BYTES - HEARTBEAT_TEMPLATE_OVERHEAD_BYTES;
/// Largest ticket a Heartbeat template can still hold next to the ticket count and its own
/// length prefix.
pub const MAX_TICKET_BYTES: usize = TICKET_TEMPLATE_BYTES - 2 * std::mem::size_of::<u32>();

/// Persistence port. The application owns commit/rollback ordering; SQLite remains an adapter.
pub trait ChainRepository {
    fn load(&self) -> Result<Option<Chain>>;
    fn save(&self, chain: &Chain) -> Result<()>;

    /// The chain to start from when `load` finds none.
    fn new_chain(&self) -> Result<Chain> {
        Chain::from_genesis().context("creating chain")
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChainStatus {
    pub height: u64,
    pub tip: [u8; 32],
    pub ledger_blocks: u64,
    pub minted: u64,
    pub tracked_tickets: usize,
    pub utxos: usize,
}

/// Small hexagonal application core around the pure consensus state machine.
pub struct Node<R> {
    repository: R,
    chain: Chain,
    pending_transactions: BTreeMap<Hash, Transaction>,
    pending_tickets: BTreeMap<Hash, TicketTransaction>,
    /// The fee and canonical size of each pending transaction and ticket, for evicting the
    /// cheapest per byte when a pool is full without encoding every entry again.
    pending_fees: BTreeMap<Hash, (u64, usize)>,
    /// Canonical bytes of all pending Ledger transactions, kept with `pending_transactions`.
    pending_transaction_bytes: usize,
    pending_candidates: BTreeMap<(Hash, u64, Hash), Sidecar>,
    reserved_inputs: BTreeSet<OutPoint>,
    /// The pending ticket that reserves each of its inputs.
    ticket_inputs: BTreeMap<OutPoint, Hash>,
    owner_index: OwnerIndex,
    used_address_index: UsedAddressIndex,
    balance_ranking: BalanceRanking,
    /// Bumped on every mempool change, so callers can persist it only when it changed.
    mempool_generation: u64,
    canonical_index: Mutex<CanonicalIndex>,
    /// Winners that may fill the next block, which depend only on the tip. Computing them runs the
    /// lottery over every tracked ticket, so candidate checks share one result per tip.
    next_winners: Mutex<Option<(Hash, Arc<InclusionWinners>)>>,
}

/// Canonical block hashes by height, for peer sync requests. Without it every locator request
/// walked and hashed the whole chain under the node lock. It follows the tip incrementally: a new
/// tip only walks back to the first block the index already holds.
#[derive(Default)]
struct CanonicalIndex {
    tip: Option<Hash>,
    hashes: Arc<Vec<Hash>>,
}

/// Outputs per owner at one tip. Rebuilt lazily once per new tip, so public wallet lookups cost
/// O(outputs of that key) instead of a scan of the whole UTXO set under the node lock.
#[derive(Default)]
struct OwnerIndex {
    tip: Option<Hash>,
    outputs: HashMap<Address, Vec<OutPoint>>,
}

/// Most an address-balance ranking keeps. Public statistics pages show far fewer.
pub const MAX_RANKED_BALANCES: usize = 100;

/// Confirmed balance of one address at the current tip.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AddressBalance {
    pub address: Address,
    pub amount: u64,
    pub outputs: usize,
}

/// The largest balances at one tip, rebuilt lazily once per new tip like `OwnerIndex`.
#[derive(Default)]
struct BalanceRanking {
    tip: Option<Hash>,
    holders: usize,
    top: Vec<AddressBalance>,
}

#[derive(Default)]
struct UsedAddressIndex {
    tip: Option<Hash>,
    chain_addresses: HashSet<Address>,
    /// Rebuilt separately so mempool churn never forces another walk of the whole chain.
    mempool_generation: Option<u64>,
    mempool_addresses: HashSet<Address>,
}

/// Every address a block shows as used: its miner, the addresses its reward split pays, its
/// tickets' keys and change, and the outputs of its Ledger transactions.
fn insert_block_addresses(addresses: &mut HashSet<Address>, block: &HeartbeatBlock) {
    addresses.insert(address_from_public_key(&block.header.miner_public_key));
    addresses.extend(block.header.reward_split.iter().map(|share| share.address));
    for ticket in &block.tickets {
        addresses.insert(address_from_public_key(&ticket.mining_public_key));
        addresses.extend(ticket.change.iter().map(|output| output.owner));
    }
    for transaction in block
        .sidecar
        .iter()
        .flat_map(|sidecar| sidecar.transactions.iter())
    {
        addresses.extend(transaction.outputs.iter().map(|output| output.owner));
    }
}

/// The fee a transaction pays if its signatures hold: its inputs in `tip` minus its outputs. It is
/// cheap next to signature checks, so a transaction that could never pay the relay minimum is
/// refused before them. `None` means validation will refuse it anyway.
fn unverified_fee(tip: &ConsensusState, transaction: &Transaction) -> Option<u64> {
    let inputs = transaction.inputs.iter().try_fold(0u64, |total, input| {
        total.checked_add(tip.utxos.get(&input.previous_output)?.value)
    })?;
    let outputs = transaction
        .outputs
        .iter()
        .try_fold(0u64, |total, output| total.checked_add(output.value))?;
    inputs.checked_sub(outputs)
}

pub fn minimum_relay_fee(canonical_size: usize) -> u64 {
    (canonical_size as u64).div_ceil(1_000) * MIN_RELAY_FEE_PER_KB
}

/// Immutable work package. Hashing can run outside the node lock; submission revalidates the
/// finished block against the indexed parent and current fork choice.
pub struct PreparedHeartbeat {
    parent: ConsensusState,
    tickets: Vec<TicketTransaction>,
    sidecar: Option<Sidecar>,
}

impl PreparedHeartbeat {
    /// The earliest valid header timestamp at or after `now`: consensus requires it to exceed
    /// the parent's median time past.
    pub fn timestamp(&self, now: u64) -> Result<u64> {
        let earliest = self
            .parent
            .median_time_past()
            .context("reading median time past")?
            .checked_add(1)
            .context("Heartbeat timestamp overflow")?;
        Ok(now.max(earliest))
    }

    /// The Heartbeat this work builds on.
    pub fn parent(&self) -> &ConsensusState {
        &self.parent
    }

    /// Work for a Stratum miner: every commitment filled in, paying `reward_split` and the rest
    /// to `miner_public_key`. The miner searches nonce, extranonce and version bits. Also returns
    /// the block's whole Heartbeat payout, which the split divides.
    pub fn template(
        &self,
        timestamp: u64,
        miner_public_key: PublicKey,
        reward_split: Vec<RewardShare>,
    ) -> Result<(HeartbeatBlock, Amount)> {
        let (block, payouts) = child_template_with_payouts(
            &self.parent,
            timestamp,
            miner_public_key,
            reward_split,
            self.tickets.clone(),
            self.sidecar.clone(),
        )
        .context("building Heartbeat template")?;
        let payout = payouts
            .heartbeat_total()
            .context("adding up the Heartbeat payout")?;
        Ok((block, payout))
    }

    /// Search for a nonce until one is found (`Some`) or `stop` is set (`None`).
    pub fn mine_until(
        self,
        timestamp: u64,
        miner_public_key: PublicKey,
        workers: usize,
        stop: &AtomicBool,
    ) -> Result<Option<HeartbeatBlock>> {
        mine_child_until(
            &self.parent,
            timestamp,
            miner_public_key,
            self.tickets,
            self.sidecar,
            workers,
            stop,
        )
        .map(|mined| mined.map(|(block, _)| block))
        .context("mining prepared Heartbeat")
    }

    /// Search for a nonce while exposing the actual attempted-hash count to the local operator.
    pub fn mine_until_counted(
        self,
        timestamp: u64,
        miner_public_key: PublicKey,
        workers: usize,
        stop: &AtomicBool,
        hashes: &AtomicU64,
    ) -> Result<Option<HeartbeatBlock>> {
        mine_child_until_counted(
            &self.parent,
            timestamp,
            miner_public_key,
            self.tickets,
            self.sidecar,
            workers,
            stop,
            hashes,
        )
        .map(|mined| mined.map(|(block, _)| block))
        .context("mining prepared Heartbeat")
    }

    pub fn mine(self, timestamp: u64, miner_public_key: PublicKey) -> Result<HeartbeatBlock> {
        mine_child(
            &self.parent,
            timestamp,
            miner_public_key,
            self.tickets,
            self.sidecar,
        )
        .map(|(block, _)| block)
        .context("mining prepared Heartbeat")
    }

    pub fn mine_with_workers(
        self,
        timestamp: u64,
        miner_public_key: PublicKey,
        workers: usize,
    ) -> Result<HeartbeatBlock> {
        mine_child_with_workers(
            &self.parent,
            timestamp,
            miner_public_key,
            self.tickets,
            self.sidecar,
            workers,
        )
        .map(|(block, _)| block)
        .context("mining prepared Heartbeat")
    }
}

impl<R: ChainRepository> Node<R> {
    pub fn open(repository: R) -> Result<Self> {
        let chain = match repository.load().context("loading chain")? {
            Some(chain) => chain,
            None => repository.new_chain()?,
        };
        Ok(Self {
            repository,
            chain,
            pending_transactions: BTreeMap::new(),
            pending_tickets: BTreeMap::new(),
            pending_fees: BTreeMap::new(),
            pending_transaction_bytes: 0,
            pending_candidates: BTreeMap::new(),
            reserved_inputs: BTreeSet::new(),
            ticket_inputs: BTreeMap::new(),
            owner_index: OwnerIndex::default(),
            used_address_index: UsedAddressIndex::default(),
            balance_ranking: BalanceRanking::default(),
            mempool_generation: 0,
            canonical_index: Mutex::new(CanonicalIndex::default()),
            next_winners: Mutex::new(None),
        })
    }

    pub fn chain(&self) -> &Chain {
        &self.chain
    }

    fn next_winners(&self) -> std::result::Result<Arc<InclusionWinners>, ConsensusError> {
        let tip = self.chain.tip_hash();
        let mut cached = self
            .next_winners
            .lock()
            .expect("next winners lock poisoned");
        if let Some((cached_tip, winners)) = cached.as_ref()
            && *cached_tip == tip
        {
            return Ok(Arc::clone(winners));
        }
        let state = self.chain.tip();
        let height = state
            .height
            .checked_add(1)
            .ok_or(ConsensusError::Arithmetic)?;
        let winners = Arc::new(inclusion_winners(state, height)?);
        *cached = Some((tip, Arc::clone(&winners)));
        Ok(winners)
    }

    fn pending_candidate_fee(
        &self,
        candidate: &Sidecar,
    ) -> std::result::Result<u64, ConsensusError> {
        validate_pending_candidate_with(self.chain.tip(), candidate, || self.next_winners())
    }

    /// The hash of every canonical block, indexed by height, genesis first.
    pub fn canonical_hashes(&self) -> Arc<Vec<Hash>> {
        let tip = self.chain.tip_hash();
        let mut index = self
            .canonical_index
            .lock()
            .expect("canonical index lock poisoned");
        if index.tip == Some(tip) {
            return Arc::clone(&index.hashes);
        }
        // Forget the tip first: an index left empty by a panic below must not pass for current.
        index.tip = None;
        let mut hashes = std::mem::take(&mut index.hashes);
        let hashes_mut = Arc::make_mut(&mut hashes);
        let mut suffix = Vec::new();
        let mut cursor = tip;
        loop {
            let block = self
                .chain
                .block(&cursor)
                .expect("canonical block is indexed");
            let height = usize::try_from(block.header.height).expect("height fits in memory");
            if hashes_mut.get(height) == Some(&cursor) {
                hashes_mut.truncate(height + 1);
                break;
            }
            suffix.push(cursor);
            match block.header.parent {
                Some(parent) => cursor = parent,
                None => {
                    hashes_mut.clear();
                    break;
                }
            }
        }
        hashes_mut.extend(suffix.into_iter().rev());
        index.tip = Some(tip);
        index.hashes = Arc::clone(&hashes);
        hashes
    }

    pub fn status(&self) -> ChainStatus {
        status_from(self.chain.tip())
    }

    pub fn pending_transaction_count(&self) -> usize {
        self.pending_transactions.len()
    }

    pub fn pending_ticket_count(&self) -> usize {
        self.pending_tickets.len()
    }

    pub fn pending_transactions(&self) -> Vec<Transaction> {
        self.pending_transactions.values().cloned().collect()
    }

    pub fn pending_tickets(&self) -> Vec<TicketTransaction> {
        self.pending_tickets.values().cloned().collect()
    }

    pub fn pending_candidates(&self) -> Vec<Sidecar> {
        self.pending_candidates.values().cloned().collect()
    }

    /// Up to `limit` pending transactions and tickets, without cloning the whole mempool.
    pub fn mempool_preview(&self, limit: usize) -> (Vec<&Transaction>, Vec<&TicketTransaction>) {
        (
            self.pending_transactions.values().take(limit).collect(),
            self.pending_tickets.values().take(limit).collect(),
        )
    }

    /// The owners of every output that pending transactions and tickets would create.
    pub fn pending_output_owners(&self) -> HashSet<Address> {
        let transactions = self
            .pending_transactions
            .values()
            .flat_map(|transaction| transaction.outputs.iter());
        let tickets = self
            .pending_tickets
            .values()
            .flat_map(|ticket| ticket.change.iter());
        transactions
            .chain(tickets)
            .map(|output| output.owner)
            .collect()
    }

    pub fn reserved_inputs(&self) -> BTreeSet<OutPoint> {
        self.reserved_inputs.clone()
    }

    pub fn is_input_reserved(&self, point: &OutPoint) -> bool {
        self.reserved_inputs.contains(point)
    }

    /// Confirmed outputs owned by `owner` at the current tip, in outpoint order.
    pub fn owned_outputs(&mut self, owner: &Address) -> Vec<(OutPoint, Output)> {
        let tip = self.chain.tip();
        if self.owner_index.tip != Some(tip.tip) {
            let mut outputs: HashMap<Address, Vec<OutPoint>> = HashMap::new();
            for (point, output) in &tip.utxos {
                outputs.entry(output.owner).or_default().push(point.clone());
            }
            self.owner_index = OwnerIndex {
                tip: Some(tip.tip),
                outputs,
            };
        }
        self.owner_index
            .outputs
            .get(owner)
            .into_iter()
            .flatten()
            .filter_map(|point| {
                tip.utxos
                    .get(point)
                    .map(|output| (point.clone(), output.clone()))
            })
            .collect()
    }

    /// The number of addresses holding confirmed outputs, and the largest balances among them in
    /// descending order (ties by address), at most `MAX_RANKED_BALANCES`.
    pub fn top_balances(&mut self) -> (usize, &[AddressBalance]) {
        let tip = self.chain.tip();
        if self.balance_ranking.tip != Some(tip.tip) {
            let mut balances: HashMap<Address, (u64, usize)> = HashMap::new();
            for output in tip.utxos.values() {
                let entry = balances.entry(output.owner).or_default();
                // The supply invariant bounds every sum by MAX_MONEY.
                entry.0 = entry.0.saturating_add(output.value);
                entry.1 += 1;
            }
            let holders = balances.len();
            let mut top: Vec<AddressBalance> = balances
                .into_iter()
                .map(|(address, (amount, outputs))| AddressBalance {
                    address,
                    amount,
                    outputs,
                })
                .collect();
            top.sort_unstable_by(|left, right| {
                right
                    .amount
                    .cmp(&left.amount)
                    .then_with(|| left.address.cmp(&right.address))
            });
            top.truncate(MAX_RANKED_BALANCES);
            self.balance_ranking = BalanceRanking {
                tip: Some(tip.tip),
                holders,
                top,
            };
        }
        (self.balance_ranking.holders, &self.balance_ranking.top)
    }

    /// Whether an address has appeared on the active chain or in the local mempool. Unlike the
    /// UTXO index this remains true after its outputs are spent, which lets a recovered
    /// deterministic wallet discover the next child address safely.
    pub fn address_used(&mut self, address: &Address) -> bool {
        let tip = self.chain.tip().tip;
        if self.used_address_index.tip != Some(tip) {
            // A tip that extends the indexed one only adds its new blocks. Anything else, a reorg
            // or the first call, walks the whole chain again.
            let indexed = self
                .used_address_index
                .tip
                .and_then(|hash| self.chain.block(&hash))
                .map(|block| (block.hash(), block.header.height));
            let mut added = HashSet::new();
            let mut cursor = Some(tip);
            let mut extends = false;
            while let Some(hash) = cursor {
                if indexed.is_some_and(|(indexed, _)| indexed == hash) {
                    extends = true;
                    break;
                }
                let Some(block) = self.chain.block(&hash) else {
                    break;
                };
                if indexed.is_some_and(|(_, height)| block.header.height <= height) {
                    break;
                }
                insert_block_addresses(&mut added, block);
                cursor = block.header.parent;
            }
            if extends {
                self.used_address_index.chain_addresses.extend(added);
            } else {
                let mut addresses = HashSet::new();
                let mut cursor = Some(tip);
                while let Some(hash) = cursor {
                    let Some(block) = self.chain.block(&hash) else {
                        break;
                    };
                    insert_block_addresses(&mut addresses, block);
                    cursor = block.header.parent;
                }
                self.used_address_index.chain_addresses = addresses;
            }
            self.used_address_index.tip = Some(tip);
        }
        if self.used_address_index.mempool_generation != Some(self.mempool_generation) {
            let mut addresses = HashSet::new();
            for transaction in self.pending_transactions.values() {
                addresses.extend(transaction.outputs.iter().map(|output| output.owner));
            }
            for ticket in self.pending_tickets.values() {
                addresses.extend(ticket.change.iter().map(|output| output.owner));
            }
            self.used_address_index.mempool_generation = Some(self.mempool_generation);
            self.used_address_index.mempool_addresses = addresses;
        }
        self.used_address_index.chain_addresses.contains(address)
            || self.used_address_index.mempool_addresses.contains(address)
    }

    pub fn has_pending_transaction(&self, id: &Hash) -> bool {
        self.pending_transactions.contains_key(id)
    }

    /// The status of the output at `point`. Spends are searched in canonical blocks from
    /// `from_height` on, so swap software passes the height at which the HTLC was locked.
    pub fn htlc_status(&self, point: &OutPoint, from_height: u64) -> HtlcStatus {
        let spending = |transaction: &Transaction| {
            transaction
                .inputs
                .iter()
                .find(|input| input.previous_output == *point)
                .map(|input| input.witness.clone())
        };
        let pending = self
            .pending_transactions
            .iter()
            .find_map(|(id, transaction)| spending(transaction).map(|witness| (*id, witness)));
        if let Some((transaction_id, witness)) = pending {
            return HtlcStatus::Pending {
                transaction_id,
                witness,
            };
        }
        if let Some(output) = self.chain.tip().utxos.get(point) {
            return HtlcStatus::Unspent {
                owner: output.owner,
                value: output.value,
            };
        }
        let pending_output = self
            .pending_transactions
            .get(&point.transaction_id)
            .and_then(|transaction| transaction.outputs.get(point.output_index as usize));
        if let Some(output) = pending_output {
            return HtlcStatus::LockPending {
                owner: output.owner,
                value: output.value,
            };
        }
        self.chain
            .canonical_blocks_after(from_height.checked_sub(1))
            .into_iter()
            .rev()
            .find_map(|block| {
                block
                    .sidecar
                    .iter()
                    .flat_map(|sidecar| sidecar.transactions.iter())
                    .find_map(|transaction| {
                        spending(transaction).map(|witness| HtlcStatus::Spent {
                            transaction_id: transaction.id(),
                            heartbeat_height: block.header.height,
                            witness,
                        })
                    })
            })
            .unwrap_or(HtlcStatus::NotFound)
    }

    pub fn pending_transaction(&self, id: &Hash) -> Option<&Transaction> {
        self.pending_transactions.get(id)
    }

    pub fn has_pending_ticket(&self, id: &Hash) -> bool {
        self.pending_tickets.contains_key(id)
    }

    pub fn pending_ticket(&self, id: &Hash) -> Option<&TicketTransaction> {
        self.pending_tickets.get(id)
    }

    pub fn has_pending_candidate(&self, hash: &Hash) -> bool {
        self.pending_candidates
            .values()
            .any(|candidate| candidate.header.hash() == *hash)
    }

    pub fn submit_transaction(&mut self, transaction: Transaction) -> Result<u64> {
        if transaction.outputs.len() > 1
            && transaction
                .outputs
                .iter()
                .any(|output| output.value < MIN_RELAY_OUTPUT_VALUE)
        {
            bail!(
                "each output of a Ledger transaction with more than one must hold at least \
                 {MIN_RELAY_OUTPUT_VALUE} units"
            );
        }
        self.resubmit_transaction(transaction)
    }

    /// Admits a transaction that this node or the chain accepted before, whatever its outputs
    /// hold: refusing it now would drop a payment already made.
    pub fn resubmit_transaction(&mut self, transaction: Transaction) -> Result<u64> {
        let id = transaction.id();
        if self.pending_transactions.contains_key(&id) {
            bail!("Ledger transaction is already pending");
        }
        let inputs = transaction
            .inputs
            .iter()
            .map(|input| input.previous_output.clone())
            .collect::<Vec<_>>();
        // A transaction that cannot fit in a Ledger block can never be mined, and its size is
        // what signature checking costs, so it is refused before any of that work.
        let size = transaction.canonical_size();
        if size > MAX_LEDGER_TRANSACTION_BYTES {
            bail!("Ledger transaction is larger than a Ledger block");
        }
        self.ensure_inputs_available(&inputs)?;
        let minimum_fee = minimum_relay_fee(size);
        if unverified_fee(self.chain.tip(), &transaction).is_some_and(|fee| fee < minimum_fee) {
            bail!("Ledger transaction fee is below the relay minimum of {minimum_fee} units");
        }
        let fee = validate_pending_transaction(self.chain.tip(), &transaction)
            .context("validating pending Ledger transaction")?;
        if fee < minimum_fee {
            bail!("Ledger transaction fee is below the relay minimum of {minimum_fee} units");
        }
        let evictions = evictions_for(
            self.pending_transactions.keys(),
            &self.pending_fees,
            (fee, size),
            Budget {
                count: self.pending_transactions.len(),
                max_count: MAX_PENDING_LEDGER_TRANSACTIONS,
                bytes: self.pending_transaction_bytes,
                max_bytes: MAX_PENDING_LEDGER_BYTES,
            },
        )
        .context(
            "Ledger transaction mempool is full of transactions paying at least as much per byte",
        )?;
        for cheapest in evictions {
            let evicted = self
                .pending_transactions
                .remove(&cheapest)
                .expect("cheapest entry is pending");
            self.pending_transaction_bytes -= evicted.canonical_size();
            self.release(
                &cheapest,
                evicted.inputs.iter().map(|input| &input.previous_output),
            );
        }
        self.reserved_inputs.extend(inputs);
        self.pending_fees.insert(id, (fee, size));
        self.pending_transaction_bytes += size;
        self.pending_transactions.insert(id, transaction);
        self.mempool_generation += 1;
        Ok(fee)
    }

    pub fn submit_ticket(&mut self, ticket: TicketTransaction) -> Result<u64> {
        let id = ticket.id();
        if self.pending_tickets.contains_key(&id) {
            bail!("mining ticket is already pending");
        }
        let inputs = ticket
            .inputs
            .iter()
            .map(|input| input.previous_output.clone())
            .collect::<Vec<_>>();
        let size = ticket.canonical_size();
        if size > MAX_TICKET_BYTES {
            bail!("mining ticket is larger than a Heartbeat block");
        }
        let replaced = self.replaced_tickets(&inputs)?;
        if !replaced.is_empty() {
            // Before the signatures are checked, so a refused replacement stays cheap.
            let fee = ticket_fee(&self.chain.tip().utxos, &ticket).unwrap_or(0);
            self.ensure_replacement_pays(&replaced, (fee, size))?;
        }
        let fee = validate_pending_ticket(self.chain.tip(), &ticket)
            .context("validating pending mining ticket")?;
        let evictions = if replaced.is_empty() {
            evictions_for(
                self.pending_tickets.keys(),
                &self.pending_fees,
                (fee, size),
                Budget {
                    count: self.pending_tickets.len(),
                    max_count: MAX_PENDING_TICKETS,
                    bytes: 0,
                    max_bytes: usize::MAX,
                },
            )
            .context("ticket mempool is full of tickets paying at least as much per byte")?
        } else {
            replaced
        };
        for cheapest in evictions {
            let evicted = self
                .pending_tickets
                .remove(&cheapest)
                .expect("cheapest entry is pending");
            self.release(
                &cheapest,
                evicted.inputs.iter().map(|input| &input.previous_output),
            );
        }
        self.ticket_inputs
            .extend(inputs.iter().map(|input| (input.clone(), id)));
        self.reserved_inputs.extend(inputs);
        self.pending_fees.insert(id, (fee, size));
        self.pending_tickets.insert(id, ticket);
        self.mempool_generation += 1;
        Ok(fee)
    }

    /// Keeps the best signed candidate seen for each winning ticket slot. Higher total fees win;
    /// the candidate hash is the deterministic tie-break. This bounds equivocation without making
    /// off-chain arrival order part of consensus.
    pub fn submit_candidate(&mut self, candidate: Sidecar) -> Result<bool> {
        let fee = self
            .pending_candidate_fee(&candidate)
            .context("validating pending signed Ledger candidate")?;
        let key = (
            candidate.header.ticket_id,
            candidate.header.slot,
            candidate.header.parent_anchor,
        );
        let hash = candidate.header.hash();
        if let Some(existing) = self.pending_candidates.get(&key) {
            let existing_fee = self
                .pending_candidate_fee(existing)
                .context("revalidating pending signed Ledger candidate")?;
            let existing_hash = existing.header.hash();
            if fee < existing_fee || (fee == existing_fee && hash >= existing_hash) {
                return Ok(false);
            }
        } else if self.pending_candidates.len() >= MAX_PENDING_CANDIDATES {
            bail!("signed Ledger candidate pool is full");
        }
        self.pending_candidates.insert(key, candidate);
        self.mempool_generation += 1;
        Ok(true)
    }

    /// Index a valid block and durably publish a new active tip. A persistence failure removes
    /// that one submission again, so callers never observe an unpersisted tip.
    pub fn submit_block(&mut self, block: HeartbeatBlock, now: u64) -> Result<bool> {
        let previous_tip = self.chain.tip().tip;
        let block_hash = block.hash();
        let activated = self.chain.submit(block, now).context("validating block")?;
        if activated && let Err(error) = self.repository.save(&self.chain) {
            self.chain.rollback_submission(block_hash, previous_tip);
            return Err(error).context("persisting activated chain");
        }
        if activated {
            let (transactions, tickets) = self.disconnected_objects(&previous_tip);
            self.reconcile_mempool();
            // What the new branch does not contain is valid again; the rest is refused here.
            self.restore_mempool(transactions, tickets, Vec::new());
        }
        Ok(activated)
    }

    pub fn mine_block(
        &mut self,
        timestamp: u64,
        miner_public_key: PublicKey,
        tickets: Vec<TicketTransaction>,
        sidecar: Option<Sidecar>,
    ) -> Result<HeartbeatBlock> {
        let (block, _) = mine_child(
            self.chain.tip(),
            timestamp,
            miner_public_key,
            tickets,
            sidecar,
        )
        .context("building block")?;
        if !self.submit_block(block.clone(), timestamp)? {
            anyhow::bail!("locally mined block did not add chainwork");
        }
        Ok(block)
    }

    /// Mine the next Heartbeat using pending tickets, the best signed Ledger candidate, or the
    /// deterministic empty deadline fallback.
    pub fn mine_next(
        &mut self,
        timestamp: u64,
        miner_public_key: PublicKey,
    ) -> Result<HeartbeatBlock> {
        let block = self.prepare_next()?.mine(timestamp, miner_public_key)?;
        if !self.submit_block(block.clone(), timestamp)? {
            anyhow::bail!("locally mined block did not add chainwork");
        }
        Ok(block)
    }

    pub fn prepare_next(&self) -> Result<PreparedHeartbeat> {
        let winners = self.next_winners().context("selecting Ledger winner")?;
        let sidecar = match &winners.required {
            Some(winner) => Some(fallback_sidecar(winner)),
            None => self
                .pending_candidates
                .values()
                .filter_map(|candidate| {
                    self.pending_candidate_fee(candidate)
                        .ok()
                        .map(|fee| (fee, candidate.header.hash(), candidate))
                })
                .max_by(|left, right| left.0.cmp(&right.0).then_with(|| right.1.cmp(&left.1)))
                .map(|(_, _, candidate)| candidate.clone()),
        };
        // Consensus applies the sidecar before the tickets, so a ticket spending an output the
        // sidecar already spends would make the whole template invalid. It stays pending instead.
        let sidecar_spent = sidecar
            .iter()
            .flat_map(|sidecar| sidecar.transactions.iter())
            .flat_map(|transaction| transaction.inputs.iter())
            .map(|input| &input.previous_output)
            .collect::<BTreeSet<_>>();
        let tickets = self.select_tickets(&sidecar_spent);
        Ok(PreparedHeartbeat {
            parent: self.chain.tip().clone(),
            tickets,
            sidecar,
        })
    }

    /// Builds unsigned drafts for every next-block winner controlled by `mining_public_key`.
    /// The wallet signs and submits them; Heartbeat miners never receive the private key.
    pub fn candidate_drafts(&self, mining_public_key: PublicKey) -> Result<Vec<Sidecar>> {
        let winners = self
            .next_winners()
            .context("selecting signed Ledger candidate winner")?;
        if winners.required.is_some() {
            return Ok(Vec::new());
        }
        // Selecting transactions is the expensive part, and most Heartbeats have no winner here.
        let own_winners = winners
            .available
            .iter()
            .filter(|winner| winner.mining_public_key == mining_public_key)
            .cloned()
            .collect::<Vec<_>>();
        if own_winners.is_empty() {
            return Ok(Vec::new());
        }
        // Activation and refund timeouts depend on the candidate's lottery height, so each height
        // gets its own selection: a refund that a newer winner may include is not held back by an
        // older one. The window spans at most `WINNER_WINDOW` heights.
        let mut selections: BTreeMap<u64, (Vec<Transaction>, Hash)> = BTreeMap::new();
        let mut drafts = Vec::new();
        for winner in own_winners {
            let (transactions, transactions_root) = selections
                .entry(winner.heartbeat_height)
                .or_insert_with(|| {
                    let transactions = self.select_ledger_transactions(winner.heartbeat_height);
                    let ids = transactions.iter().map(Transaction::id).collect::<Vec<_>>();
                    (transactions, merkle_root(&ids))
                });
            if transactions.is_empty() {
                continue;
            }
            drafts.push(Sidecar {
                header: CandidateHeader {
                    version: PROTOCOL_VERSION,
                    lottery_heartbeat: winner.heartbeat,
                    lottery_height: winner.heartbeat_height,
                    parent_anchor: winner.parent_anchor,
                    ticket_id: winner.ticket_id,
                    slot: winner.slot,
                    lottery_output: winner.output,
                    transactions_root: *transactions_root,
                    signature: Vec::new(),
                },
                transactions: transactions.clone(),
            });
        }
        Ok(drafts)
    }

    fn select_ledger_transactions(&self, reference_height: u64) -> Vec<Transaction> {
        let mut candidates = self
            .pending_transactions
            .iter()
            .filter_map(|(id, transaction)| {
                validate_pending_transactions_at(
                    self.chain.tip(),
                    std::slice::from_ref(transaction),
                    reference_height,
                )
                .ok()
                .map(|fee| (fee, *id, transaction))
            })
            .collect::<Vec<_>>();
        // Like Heartbeat templates, reserve the header up front: the winner's signature is added
        // after selection, so counting an unsigned header could overfill the signed block.
        let select = |candidates: &[(Amount, Hash, &Transaction)]| {
            select_template(
                candidates,
                Template {
                    capacity: usize::MAX,
                    used_bytes: std::mem::size_of::<u32>(),
                    byte_limit: MAX_LEDGER_SIDECAR_BYTES - LEDGER_TEMPLATE_OVERHEAD_BYTES,
                },
                |transaction| {
                    transaction
                        .inputs
                        .iter()
                        .map(|input| &input.previous_output)
                        .collect()
                },
                Transaction::canonical_size,
                Transaction::id,
                |candidate| {
                    validate_pending_transactions_at(self.chain.tip(), candidate, reference_height)
                        .is_ok()
                },
            )
        };
        let fees = candidates
            .iter()
            .map(|(fee, id, _)| (*id, *fee))
            .collect::<BTreeMap<_, _>>();
        let total = |selected: &[Transaction]| {
            selected
                .iter()
                .filter_map(|transaction| fees.get(&transaction.id()))
                .fold(0u64, |total, fee| total.saturating_add(*fee))
        };
        sort_by_fee_rate(&mut candidates, Transaction::canonical_size);
        let by_rate = select(&candidates);
        if by_rate.len() == candidates.len() {
            return by_rate;
        }
        // Nodes keep the candidate with the highest total fee, so this must be the better of both
        // orders: a large transaction still wins when it pays more than all it displaces.
        candidates.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
        let by_fee = select(&candidates);
        if total(&by_fee) > total(&by_rate) {
            by_fee
        } else {
            by_rate
        }
    }

    fn select_tickets(&self, excluded_inputs: &BTreeSet<&OutPoint>) -> Vec<TicketTransaction> {
        let mut candidates = self
            .pending_tickets
            .iter()
            .filter(|(_, ticket)| {
                ticket
                    .inputs
                    .iter()
                    .all(|input| !excluded_inputs.contains(&input.previous_output))
            })
            .filter_map(|(id, ticket)| {
                validate_pending_ticket(self.chain.tip(), ticket)
                    .ok()
                    .map(|fee| (fee, *id, ticket))
            })
            .collect::<Vec<_>>();
        sort_by_fee_rate(&mut candidates, TicketTransaction::canonical_size);

        // Excess tickets stay pending: a template over the tracked cap could never be mined.
        select_template(
            &candidates,
            Template {
                capacity: tracked_ticket_capacity(self.chain.tip()).unwrap_or(0),
                used_bytes: std::mem::size_of::<u32>(),
                byte_limit: TICKET_TEMPLATE_BYTES,
            },
            |ticket| {
                ticket
                    .inputs
                    .iter()
                    .map(|input| &input.previous_output)
                    .collect()
            },
            TicketTransaction::canonical_size,
            TicketTransaction::id,
            |candidate| validate_pending_tickets(self.chain.tip(), candidate).is_ok(),
        )
    }

    /// What the next Heartbeat template has left for a ticket, given the pending tickets other
    /// than `own`. It uses the fees found when they were accepted, so it checks no signatures.
    pub fn ticket_space(&self, own: Option<&Hash>) -> TicketSpace {
        let mut pending = self
            .pending_tickets
            .keys()
            .filter(|id| Some(*id) != own)
            .filter_map(|id| self.pending_fees.get(id))
            .map(|(fee, size)| FeeRate(*fee, *size))
            .collect::<Vec<_>>();
        pending.sort_unstable_by(|left, right| right.cmp(left));
        TicketSpace {
            pending,
            capacity: tracked_ticket_capacity(self.chain.tip()).unwrap_or(0),
        }
    }

    /// The pending tickets a new ticket spending `inputs` would replace. Any other reserved input
    /// belongs to a Ledger transaction, which a ticket never replaces.
    fn replaced_tickets(&self, inputs: &[OutPoint]) -> Result<Vec<Hash>> {
        let mut unique = BTreeSet::new();
        let mut replaced = BTreeSet::new();
        for input in inputs {
            if !unique.insert(input) {
                bail!("object spends the same input more than once");
            }
            if let Some(id) = self.ticket_inputs.get(input) {
                replaced.insert(*id);
            } else if self.reserved_inputs.contains(input) {
                bail!("input is already reserved by the mempool");
            }
        }
        Ok(replaced.into_iter().collect())
    }

    fn ensure_replacement_pays(&self, replaced: &[Hash], cost: (u64, usize)) -> Result<()> {
        let costs = replaced
            .iter()
            .filter_map(|id| self.pending_fees.get(id).copied())
            .collect::<Vec<_>>();
        let minimum = costs
            .iter()
            .fold(0u64, |total, (fee, _)| total.saturating_add(*fee))
            .saturating_mul(TICKET_REPLACEMENT_FEE_FACTOR);
        if cost.0 < minimum {
            bail!(
                "input is already reserved by the mempool; replacing its pending ticket needs a \
                 fee of at least {minimum} units"
            );
        }
        let rate = FeeRate(cost.0, cost.1);
        if costs.iter().any(|(fee, size)| rate <= FeeRate(*fee, *size)) {
            bail!("a replacement ticket must pay more per byte than the pending ticket");
        }
        Ok(())
    }

    fn ensure_inputs_available(&self, inputs: &[OutPoint]) -> Result<()> {
        let mut unique = BTreeSet::new();
        for input in inputs {
            if !unique.insert(input) {
                bail!("object spends the same input more than once");
            }
            if self.reserved_inputs.contains(input) {
                bail!("input is already reserved by the mempool");
            }
        }
        Ok(())
    }

    pub fn mempool_generation(&self) -> u64 {
        self.mempool_generation
    }

    /// Re-submits saved mempool entries through the normal validation path. Entries that were
    /// mined or became invalid while the node was stopped are dropped; returns how many remain.
    pub fn restore_mempool(
        &mut self,
        transactions: Vec<Transaction>,
        tickets: Vec<TicketTransaction>,
        candidates: Vec<Sidecar>,
    ) -> usize {
        let mut restored = 0;
        for ticket in tickets {
            restored += usize::from(self.submit_ticket(ticket).is_ok());
        }
        for transaction in transactions {
            restored += usize::from(self.resubmit_transaction(transaction).is_ok());
        }
        for candidate in candidates {
            restored += usize::from(self.submit_candidate(candidate).unwrap_or(false));
        }
        restored
    }

    fn disconnected_objects(
        &self,
        previous_tip: &Hash,
    ) -> (Vec<Transaction>, Vec<TicketTransaction>) {
        let disconnected = self.chain.blocks_off_active_chain(previous_tip);
        let transactions = disconnected
            .iter()
            .filter_map(|block| block.sidecar.as_ref())
            .flat_map(|sidecar| sidecar.transactions.iter().cloned())
            .collect();
        let tickets = disconnected
            .iter()
            .flat_map(|block| block.tickets.iter().cloned())
            .collect();
        (transactions, tickets)
    }

    /// Drops an evicted entry's fee and hands its inputs back.
    fn release<'a>(&mut self, id: &Hash, inputs: impl IntoIterator<Item = &'a OutPoint>) {
        self.pending_fees.remove(id);
        for input in inputs {
            self.reserved_inputs.remove(input);
            self.ticket_inputs.remove(input);
        }
    }

    fn reconcile_mempool(&mut self) {
        self.mempool_generation += 1;
        let tip = self.chain.tip();
        let mut fees = BTreeMap::new();
        self.pending_transactions.retain(|id, transaction| {
            validate_pending_transaction(tip, transaction)
                .map(|fee| fees.insert(*id, (fee, transaction.canonical_size())))
                .is_ok()
        });
        self.pending_tickets.retain(|id, ticket| {
            validate_pending_ticket(tip, ticket)
                .map(|fee| fees.insert(*id, (fee, ticket.canonical_size())))
                .is_ok()
        });
        self.pending_transaction_bytes = self
            .pending_transactions
            .keys()
            .filter_map(|id| fees.get(id))
            .map(|(_, size)| size)
            .sum();
        self.pending_fees = fees;
        let mut candidates = std::mem::take(&mut self.pending_candidates);
        candidates.retain(|_, candidate| self.pending_candidate_fee(candidate).is_ok());
        self.pending_candidates = candidates;
        self.reserved_inputs.clear();
        self.reserved_inputs.extend(
            self.pending_transactions
                .values()
                .flat_map(|transaction| transaction.inputs.iter())
                .map(|input| input.previous_output.clone()),
        );
        self.ticket_inputs = self
            .pending_tickets
            .iter()
            .flat_map(|(id, ticket)| {
                ticket
                    .inputs
                    .iter()
                    .map(|input| (input.previous_output.clone(), *id))
            })
            .collect();
        self.reserved_inputs
            .extend(self.ticket_inputs.keys().cloned());
    }
}

fn fallback_sidecar(winner: &Winner) -> Sidecar {
    Sidecar {
        header: CandidateHeader {
            version: PROTOCOL_VERSION,
            lottery_heartbeat: winner.heartbeat,
            lottery_height: winner.heartbeat_height,
            parent_anchor: winner.parent_anchor,
            ticket_id: winner.ticket_id,
            slot: winner.slot,
            lottery_output: winner.output,
            transactions_root: merkle_root(&[]),
            signature: Vec::new(),
        },
        transactions: Vec::new(),
    }
}

/// A fee and the canonical bytes it pays for, ordered by fee per byte without rounding.
#[derive(Clone, Copy, Debug)]
struct FeeRate(Amount, usize);

impl Ord for FeeRate {
    fn cmp(&self, other: &Self) -> RateOrdering {
        let scaled = |fee: Amount, size: usize| u128::from(fee) * size.max(1) as u128;
        scaled(self.0, other.1).cmp(&scaled(other.0, self.1))
    }
}

impl PartialOrd for FeeRate {
    fn partial_cmp(&self, other: &Self) -> Option<RateOrdering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for FeeRate {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for FeeRate {}

/// The pending tickets a new one competes with for the next Heartbeat template.
pub struct TicketSpace {
    /// Best first, the order a template takes them in.
    pending: Vec<FeeRate>,
    capacity: usize,
}

impl TicketSpace {
    /// Lowest fee that gets a ticket of `size` bytes selected.
    pub fn fee_for(&self, size: usize) -> Amount {
        if self.capacity == 0 {
            return 1;
        }
        let encoded = |size: usize| std::mem::size_of::<u32>() + size;
        let mut free = TICKET_TEMPLATE_BYTES - std::mem::size_of::<u32>();
        let mut selected = 0;
        // The first pending ticket that leaves too little room for this one is the one to outbid.
        for FeeRate(fee, pending_size) in &self.pending {
            let bytes = encoded(*pending_size);
            if bytes > free {
                continue;
            }
            if selected + 1 >= self.capacity || free - bytes < encoded(size) {
                let outbid = u128::from(*fee) * size as u128 / (*pending_size).max(1) as u128 + 1;
                return Amount::try_from(outbid).unwrap_or(Amount::MAX);
            }
            free -= bytes;
            selected += 1;
        }
        1
    }
}

/// A pool's current use and limits.
struct Budget {
    count: usize,
    max_count: usize,
    bytes: usize,
    max_bytes: usize,
}

/// The entries to evict from a pool using `budget` so `candidate` (fee, size) fits: the cheapest
/// per byte first, each paying strictly less per byte than the candidate. `None` when the
/// candidate cannot fit that way, so nothing is evicted for an object that is then refused. Ties
/// go to the higher id, so eviction does not depend on arrival order.
fn evictions_for<'a>(
    ids: impl IntoIterator<Item = &'a Hash>,
    costs: &BTreeMap<Hash, (u64, usize)>,
    candidate: (u64, usize),
    budget: Budget,
) -> Option<Vec<Hash>> {
    let fits = |count: usize, bytes: usize| {
        count < budget.max_count
            && bytes
                .checked_add(candidate.1)
                .is_some_and(|total| total <= budget.max_bytes)
    };
    let (mut count, mut bytes) = (budget.count, budget.bytes);
    if fits(count, bytes) {
        return Some(Vec::new());
    }
    if candidate.1 > budget.max_bytes {
        return None;
    }
    let candidate_rate = FeeRate(candidate.0, candidate.1);
    let mut cheaper = ids
        .into_iter()
        .map(|id| (*id, costs.get(id).copied().unwrap_or((0, 1))))
        .filter(|(_, (fee, size))| FeeRate(*fee, *size) < candidate_rate)
        .collect::<Vec<_>>();
    cheaper.sort_by(|(left_id, left), (right_id, right)| {
        FeeRate(left.0, left.1)
            .cmp(&FeeRate(right.0, right.1))
            .then_with(|| right_id.cmp(left_id))
    });
    let mut evicted = Vec::new();
    for (id, (_, size)) in cheaper {
        evicted.push(id);
        count -= 1;
        bytes = bytes.saturating_sub(size);
        if fits(count, bytes) {
            return Some(evicted);
        }
    }
    None
}

/// Sorts template candidates best first: by fee per byte, because bytes are what runs out. By
/// absolute fee, one object that fills the block would displace every smaller one by paying a
/// single unit more.
fn sort_by_fee_rate<T>(candidates: &mut [(Amount, Hash, &T)], size: impl Fn(&T) -> usize) {
    candidates.sort_by_cached_key(|(fee, id, item)| (Reverse(FeeRate(*fee, size(item))), *id));
}

struct Template {
    /// Most items the template may hold.
    capacity: usize,
    /// Encoded bytes the template uses before any item.
    used_bytes: usize,
    byte_limit: usize,
}

/// Fills a template from `candidates`, sorted best first, each already valid on its own against
/// the tip. A batch reads every input from the tip, so items that spend disjoint inputs stay valid
/// together; one pass with a spent set then gives the same selection as re-validating the growing
/// set after every item, without its quadratic cost. The result is still validated once, and the
/// slow selection runs only if that ever fails.
fn select_template<T: Clone>(
    candidates: &[(u64, Hash, &T)],
    template: Template,
    inputs: impl Fn(&T) -> Vec<&OutPoint>,
    size: impl Fn(&T) -> usize,
    id: impl Fn(&T) -> Hash + Copy,
    valid: impl Fn(&[T]) -> bool,
) -> Vec<T> {
    let item_size = |item: &T| std::mem::size_of::<u32>() + size(item);
    let mut used_bytes = template.used_bytes;
    let mut fees = 0u64;
    let mut spent = BTreeSet::new();
    let mut selected = Vec::new();
    for (fee, _, item) in candidates {
        if selected.len() >= template.capacity {
            break;
        }
        let item_bytes = item_size(item);
        let item_inputs = inputs(item);
        let Some(total) = fees.checked_add(*fee) else {
            continue;
        };
        if used_bytes + item_bytes > template.byte_limit
            || item_inputs.iter().any(|point| spent.contains(*point))
        {
            continue;
        }
        spent.extend(item_inputs);
        fees = total;
        used_bytes += item_bytes;
        selected.push((*item).clone());
    }
    selected.sort_by_key(id);
    if valid(&selected) {
        return selected;
    }
    eprintln!(
        "warning: a template of independent mempool objects failed validation; selecting one by one"
    );

    let mut used_bytes = template.used_bytes;
    let mut selected = Vec::new();
    for (_, _, item) in candidates {
        if selected.len() >= template.capacity {
            break;
        }
        let item_bytes = item_size(item);
        if used_bytes + item_bytes > template.byte_limit {
            continue;
        }
        if select_canonical_if_valid(&mut selected, (*item).clone(), id, |candidate| {
            valid(candidate)
        }) {
            used_bytes += item_bytes;
        }
    }
    selected
}

/// Insert into canonical order only after the complete candidate set validates. In particular,
/// rejecting an item must not remove a different item after sorting.
fn select_canonical_if_valid<T: Clone>(
    selected: &mut Vec<T>,
    item: T,
    id: impl Fn(&T) -> Hash,
    valid: impl FnOnce(&[T]) -> bool,
) -> bool {
    let mut candidate = selected.clone();
    candidate.push(item);
    candidate.sort_by_key(id);
    if !valid(&candidate) {
        return false;
    }
    *selected = candidate;
    true
}

fn status_from(state: &ConsensusState) -> ChainStatus {
    ChainStatus {
        height: state.height,
        tip: state.tip,
        ledger_blocks: state.ledger_blocks,
        minted: state.minted,
        tracked_tickets: state.tickets.len(),
        utxos: state.utxos.len(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use ed25519_dalek::{Signer, SigningKey};

    use super::*;
    use crate::consensus::{
        Amount, GENESIS_MINER, GENESIS_REWARD, HEARTBEAT_TARGET_INTERVAL_SECS,
        INITIAL_LEDGER_SUBSIDY, Input, Output, TicketInput, chain_params, minimum_ticket_budget,
    };

    const GENESIS_SECRET: [u8; 32] = [
        0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c,
        0xc4, 0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae,
        0x7f, 0x60,
    ];

    #[test]
    fn template_overheads_cover_the_signed_headers() {
        let sidecar = Sidecar {
            header: CandidateHeader {
                version: PROTOCOL_VERSION,
                lottery_heartbeat: [0; 32],
                lottery_height: u64::MAX,
                parent_anchor: [0; 32],
                ticket_id: [0; 32],
                slot: u64::MAX,
                lottery_output: [0; 32],
                transactions_root: merkle_root(&[]),
                signature: vec![0; 64],
            },
            transactions: Vec::new(),
        };
        // The empty sidecar already holds its transaction count.
        assert!(sidecar.canonical_size() <= LEDGER_TEMPLATE_OVERHEAD_BYTES);
        // The largest admitted transaction is exactly what a template still selects on its own.
        let template_room = MAX_LEDGER_SIDECAR_BYTES - LEDGER_TEMPLATE_OVERHEAD_BYTES;
        assert_eq!(4 + 4 + MAX_LEDGER_TRANSACTION_BYTES, template_room);
        assert_eq!(4 + 4 + MAX_TICKET_BYTES, MAX_HEARTBEAT_BLOCK_BYTES - 512);
    }

    #[derive(Clone, Default)]
    struct MemoryRepository {
        state: Arc<Mutex<Option<Chain>>>,
        fail_load: Arc<Mutex<bool>>,
        fail_new_chain: Arc<Mutex<bool>>,
        fail_save: Arc<Mutex<bool>>,
    }

    impl ChainRepository for MemoryRepository {
        fn load(&self) -> Result<Option<Chain>> {
            if *self.fail_load.lock().unwrap() {
                anyhow::bail!("injected load failure");
            }
            Ok(self.state.lock().unwrap().clone())
        }

        fn save(&self, chain: &Chain) -> Result<()> {
            if *self.fail_save.lock().unwrap() {
                anyhow::bail!("injected save failure");
            }
            *self.state.lock().unwrap() = Some(chain.clone());
            Ok(())
        }

        fn new_chain(&self) -> Result<Chain> {
            if *self.fail_new_chain.lock().unwrap() {
                anyhow::bail!("injected new-chain failure");
            }
            Chain::from_genesis().context("creating chain")
        }
    }

    fn signed_genesis_transaction(node: &Node<MemoryRepository>) -> Transaction {
        let signing_key = SigningKey::from_bytes(&GENESIS_SECRET);
        let mut transaction = Transaction {
            version: PROTOCOL_VERSION,
            inputs: vec![Input::key(
                node.chain().tip().utxos.keys().next().unwrap().clone(),
                GENESIS_MINER,
            )],
            outputs: vec![Output {
                owner: [41; 32],
                value: GENESIS_REWARD - 1,
            }],
        };
        *transaction.inputs[0].signature_mut() = signing_key
            .sign(&transaction.signing_digest(0, &[GENESIS_REWARD]).unwrap())
            .to_bytes()
            .to_vec();
        transaction
    }

    fn signed_genesis_ticket(node: &Node<MemoryRepository>) -> TicketTransaction {
        let signing_key = SigningKey::from_bytes(&GENESIS_SECRET);
        let budget = minimum_ticket_budget(1, INITIAL_LEDGER_SUBSIDY).unwrap();
        let mut ticket = TicketTransaction {
            version: PROTOCOL_VERSION,
            inputs: vec![TicketInput {
                previous_output: node.chain().tip().utxos.keys().next().unwrap().clone(),
                public_key: GENESIS_MINER,
                signature: Vec::new(),
            }],
            budget,
            duration: 1,
            mining_public_key: [42; 32],
            lottery_seed: [43; 32],
            change: Some(Output {
                owner: crate::consensus::address_from_public_key(&GENESIS_MINER),
                value: GENESIS_REWARD - budget - 1,
            }),
        };
        ticket.inputs[0].signature = signing_key
            .sign(&ticket.signing_digest(0, &[GENESIS_REWARD]).unwrap())
            .to_bytes()
            .to_vec();
        ticket
    }

    #[test]
    fn open_mine_and_resume_use_the_repository_port() {
        let repository = MemoryRepository::default();
        let mut node = Node::open(repository.clone()).unwrap();
        node.mine_block(
            chain_params().genesis_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS,
            [31; 32],
            Vec::new(),
            None,
        )
        .unwrap();
        let resumed = Node::open(repository).unwrap();
        assert_eq!(resumed.status(), node.status());
        assert_eq!(resumed.status().height, 1);
    }

    #[test]
    fn repository_open_failures_are_propagated() {
        let repository = MemoryRepository::default();
        *repository.fail_load.lock().unwrap() = true;
        assert!(Node::open(repository).is_err());

        let repository = MemoryRepository::default();
        *repository.fail_new_chain.lock().unwrap() = true;
        assert!(Node::open(repository).is_err());
    }

    #[test]
    fn persistence_failure_rolls_back_the_in_memory_tip() {
        let repository = MemoryRepository::default();
        let mut node = Node::open(repository.clone()).unwrap();
        *repository.fail_save.lock().unwrap() = true;
        let before = node.status();
        let block = node
            .prepare_next()
            .unwrap()
            .mine(
                chain_params().genesis_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS,
                [32; 32],
            )
            .unwrap();
        let block_hash = block.hash();
        assert!(
            node.submit_block(
                block,
                chain_params().genesis_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS
            )
            .is_err()
        );
        assert_eq!(node.status(), before);
        assert!(node.chain().block(&block_hash).is_none());
        assert_eq!(Node::open(repository).unwrap().status(), before);
    }

    #[test]
    fn a_new_tip_does_not_verify_pending_signatures_again() {
        let mut node = Node::open(MemoryRepository::default()).unwrap();
        let transaction = signed_genesis_transaction(&node);
        let mut tampered = transaction.clone();
        node.submit_transaction(transaction).unwrap();

        let before = crate::consensus::signature_verifications();
        node.mine_next(
            chain_params().genesis_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS,
            [44; 32],
        )
        .unwrap();

        assert_eq!(node.pending_transaction_count(), 1);
        assert_eq!(crate::consensus::signature_verifications(), before);

        // The cache holds only what verified: another signature on the same message is checked.
        tampered.inputs[0].signature_mut()[0] ^= 1;
        let mut fresh = Node::open(MemoryRepository::default()).unwrap();
        assert!(fresh.submit_transaction(tampered).is_err());
        assert_eq!(crate::consensus::signature_verifications(), before + 1);
    }

    #[test]
    fn address_usage_cache_is_invalidated_when_a_tip_drops_a_mempool_object() {
        let mut node = Node::open(MemoryRepository::default()).unwrap();
        let transaction = signed_genesis_transaction(&node);
        let recipient = transaction.outputs[0].owner;
        node.submit_transaction(transaction).unwrap();
        assert!(node.address_used(&recipient));

        let mut competing = Node::open(MemoryRepository::default()).unwrap();
        let ticket = signed_genesis_ticket(&competing);
        competing.submit_ticket(ticket).unwrap();
        let block = competing
            .mine_next(
                chain_params().genesis_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS,
                [44; 32],
            )
            .unwrap();
        assert!(
            node.submit_block(
                block,
                chain_params().genesis_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS
            )
            .unwrap()
        );

        assert_eq!(node.pending_transaction_count(), 0);
        assert!(!node.address_used(&recipient));
    }

    #[test]
    fn address_usage_follows_new_blocks_and_reorgs() {
        let mut node = Node::open(MemoryRepository::default()).unwrap();
        let mut fork = Node::open(MemoryRepository::default()).unwrap();
        assert!(!node.address_used(&address_from_public_key(&[44; 32])));

        let first = chain_params().genesis_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        node.mine_next(first, [44; 32]).unwrap();
        assert!(node.address_used(&address_from_public_key(&[44; 32])));
        node.mine_next(first + HEARTBEAT_TARGET_INTERVAL_SECS, [45; 32])
            .unwrap();
        assert!(node.address_used(&address_from_public_key(&[45; 32])));

        // A heavier branch from genesis replaces both blocks.
        for (index, miner) in [[46; 32], [47; 32], [48; 32]].into_iter().enumerate() {
            let timestamp = first + index as u64 * HEARTBEAT_TARGET_INTERVAL_SECS;
            let block = fork.mine_next(timestamp, miner).unwrap();
            node.submit_block(block, timestamp).unwrap();
        }
        assert_eq!(node.chain().tip().tip, fork.chain().tip().tip);
        assert!(node.address_used(&address_from_public_key(&[48; 32])));
        assert!(!node.address_used(&address_from_public_key(&[44; 32])));
        assert!(!node.address_used(&address_from_public_key(&[45; 32])));
    }

    #[test]
    fn balance_ranking_follows_the_tip() {
        let mut node = Node::open(MemoryRepository::default()).unwrap();
        let (holders, top) = node.top_balances();
        assert_eq!(holders, 1);
        assert_eq!(
            top,
            [AddressBalance {
                address: address_from_public_key(&GENESIS_MINER),
                amount: GENESIS_REWARD,
                outputs: 1,
            }]
        );

        let ticket = signed_genesis_ticket(&node);
        node.submit_ticket(ticket).unwrap();
        node.mine_next(
            chain_params().genesis_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS,
            [44; 32],
        )
        .unwrap();
        let tip = node.chain().tip().clone();
        let (holders, top) = node.top_balances();
        let spendable: u64 = tip.utxos.values().map(|output| output.value).sum();
        assert_eq!(holders, top.len());
        assert_eq!(top.iter().map(|entry| entry.amount).sum::<u64>(), spendable);
        assert!(top.windows(2).all(|pair| pair[0].amount >= pair[1].amount));
        assert!(
            top.iter()
                .any(|entry| entry.address == address_from_public_key(&[44; 32]))
        );
    }

    #[test]
    fn relay_fee_rounds_up_at_each_kilobyte_boundary() {
        assert_eq!(minimum_relay_fee(0), 0);
        assert_eq!(minimum_relay_fee(1), 1);
        assert_eq!(minimum_relay_fee(1_000), 1);
        assert_eq!(minimum_relay_fee(1_001), 2);
    }

    #[test]
    fn unpayable_or_oversized_transactions_are_refused_before_signature_checks() {
        let mut node = Node::open(MemoryRepository::default()).unwrap();
        let mut free = signed_genesis_transaction(&node);
        free.outputs[0].value = GENESIS_REWARD;
        *free.inputs[0].signature_mut() = vec![0; 64];
        let error = node.submit_transaction(free).unwrap_err();
        assert!(
            format!("{error:#}").contains("below the relay minimum"),
            "{error:#}"
        );

        let mut oversized = signed_genesis_transaction(&node);
        oversized.outputs = vec![
            Output {
                owner: [41; 32],
                value: MIN_RELAY_OUTPUT_VALUE,
            };
            MAX_LEDGER_SIDECAR_BYTES / 40
        ];
        let error = node.submit_transaction(oversized).unwrap_err();
        assert!(
            format!("{error:#}").contains("larger than a Ledger block"),
            "{error:#}"
        );
    }

    #[test]
    fn tiny_outputs_are_relayed_only_when_alone() {
        let mut node = Node::open(MemoryRepository::default()).unwrap();
        let template = signed_genesis_transaction(&node);
        let spending = |values: &[Amount]| {
            let mut transaction = template.clone();
            transaction.outputs = values
                .iter()
                .map(|value| Output {
                    owner: [41; 32],
                    value: *value,
                })
                .collect();
            let digest = transaction.signing_digest(0, &[GENESIS_REWARD]).unwrap();
            *transaction.inputs[0].signature_mut() = SigningKey::from_bytes(&GENESIS_SECRET)
                .sign(&digest)
                .to_bytes()
                .to_vec();
            transaction
        };

        let rest = GENESIS_REWARD - 2 * MIN_RELAY_OUTPUT_VALUE;
        let error = node
            .submit_transaction(spending(&[rest, MIN_RELAY_OUTPUT_VALUE - 1]))
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("must hold at least"),
            "{error:#}"
        );
        assert_eq!(node.pending_transaction_count(), 0);

        node.submit_transaction(spending(&[rest, MIN_RELAY_OUTPUT_VALUE]))
            .unwrap();
        let mut other = Node::open(MemoryRepository::default()).unwrap();
        other.submit_transaction(spending(&[1])).unwrap();

        // One accepted before this rule survives a restart.
        let mut restarted = Node::open(MemoryRepository::default()).unwrap();
        let old = spending(&[rest, 1]);
        assert_eq!(
            restarted.restore_mempool(vec![old], Vec::new(), Vec::new()),
            1
        );
    }

    #[test]
    fn mempool_reservations_prevent_cross_pool_double_spends() {
        let mut node = Node::open(MemoryRepository::default()).unwrap();
        let transaction = signed_genesis_transaction(&node);
        let ticket = signed_genesis_ticket(&node);

        assert_eq!(node.submit_transaction(transaction.clone()).unwrap(), 1);
        assert!(node.submit_transaction(transaction).is_err());
        assert!(node.submit_ticket(ticket).is_err());
        assert_eq!(node.pending_transaction_count(), 1);
        assert_eq!(node.pending_ticket_count(), 0);
    }

    #[test]
    fn mined_tickets_leave_the_mempool_after_activation() {
        let mut node = Node::open(MemoryRepository::default()).unwrap();
        let ticket = signed_genesis_ticket(&node);
        assert_eq!(node.submit_ticket(ticket).unwrap(), 1);

        let block = node
            .mine_next(
                chain_params().genesis_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS,
                [44; 32],
            )
            .unwrap();

        assert_eq!(block.tickets.len(), 1);
        assert_eq!(node.pending_ticket_count(), 0);
        assert_eq!(node.status().height, 1);
    }

    #[test]
    fn objects_from_disconnected_blocks_return_to_the_mempool() {
        let mut node = Node::open(MemoryRepository::default()).unwrap();
        let ticket = signed_genesis_ticket(&node);
        node.submit_ticket(ticket.clone()).unwrap();
        let first = chain_params().genesis_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        let mined = node.mine_next(first, [44; 32]).unwrap();
        assert_eq!(mined.tickets, std::slice::from_ref(&ticket));

        let mut other = Node::open(MemoryRepository::default()).unwrap();
        let heavier = [
            other.mine_next(first, [45; 32]).unwrap(),
            other
                .mine_next(first + HEARTBEAT_TARGET_INTERVAL_SECS, [45; 32])
                .unwrap(),
        ];
        let now = first + 2 * HEARTBEAT_TARGET_INTERVAL_SECS;
        assert_eq!(node.pending_ticket_count(), 0);
        for block in heavier {
            node.submit_block(block, now).unwrap();
        }

        assert_eq!(node.status().tip, other.status().tip);
        assert!(node.has_pending_ticket(&ticket.id()));
        assert_eq!(node.reserved_inputs().len(), 1);
    }

    #[test]
    fn canonical_hashes_follow_new_tips_and_reorgs() {
        let canonical = |node: &Node<MemoryRepository>| {
            node.chain()
                .canonical_blocks()
                .into_iter()
                .map(HeartbeatBlock::hash)
                .collect::<Vec<_>>()
        };
        let mut node = Node::open(MemoryRepository::default()).unwrap();
        assert_eq!(*node.canonical_hashes(), canonical(&node));
        let first = chain_params().genesis_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        node.mine_next(first, [44; 32]).unwrap();
        let held = node.canonical_hashes();
        assert_eq!(*held, canonical(&node));

        let mut other = Node::open(MemoryRepository::default()).unwrap();
        let heavier = [
            other.mine_next(first, [45; 32]).unwrap(),
            other
                .mine_next(first + HEARTBEAT_TARGET_INTERVAL_SECS, [45; 32])
                .unwrap(),
        ];
        for block in heavier {
            node.submit_block(block, first + 2 * HEARTBEAT_TARGET_INTERVAL_SECS)
                .unwrap();
        }

        assert_eq!(*node.canonical_hashes(), canonical(&other));
        assert_eq!(node.canonical_hashes().len(), 3);
        // A caller holding an earlier index keeps the view it was given.
        assert_eq!(held.len(), 2);
        assert_ne!(held[1], node.canonical_hashes()[1]);
    }

    #[test]
    fn a_saved_mempool_is_revalidated_when_restored() {
        let mut node = Node::open(MemoryRepository::default()).unwrap();
        let transaction = signed_genesis_transaction(&node);
        let ticket = signed_genesis_ticket(&node);
        let before = node.mempool_generation();
        node.submit_transaction(transaction.clone()).unwrap();
        assert!(node.mempool_generation() > before);

        // Restoring revalidates every entry: tickets go first, so the saved transaction that
        // spends the same genesis output conflicts and is dropped instead of restored.
        let mut restarted = Node::open(MemoryRepository::default()).unwrap();
        assert_eq!(
            restarted.restore_mempool(node.pending_transactions(), vec![ticket], Vec::new()),
            1
        );
        assert_eq!(restarted.pending_ticket_count(), 1);
        assert_eq!(restarted.pending_transaction_count(), 0);
        assert_eq!(
            restarted.restore_mempool(vec![transaction], Vec::new(), Vec::new()),
            0
        );
    }

    #[test]
    fn template_selection_skips_spent_inputs_and_respects_its_limits() {
        #[derive(Clone, Debug, Eq, PartialEq)]
        struct Item {
            id: Hash,
            input: OutPoint,
            size: usize,
        }
        let point = |index| OutPoint {
            transaction_id: [index; 32],
            output_index: 0,
        };
        let item = |id, input, size| Item {
            id: [id; 32],
            input: point(input),
            size,
        };
        let items = [
            item(9, 1, 10),
            item(8, 1, 10),
            item(7, 2, 1_000),
            item(6, 3, 10),
        ];
        let candidates = items
            .iter()
            .map(|item| (1, item.id, item))
            .collect::<Vec<_>>();
        let template = |capacity| Template {
            capacity,
            used_bytes: 0,
            byte_limit: 100,
        };
        let select = |capacity, valid: &dyn Fn(&[Item]) -> bool| {
            select_template(
                &candidates,
                template(capacity),
                |item: &Item| vec![&item.input],
                |item: &Item| item.size,
                |item: &Item| item.id,
                valid,
            )
        };

        // The second spender of input 1 and the oversized item are skipped; ids come out sorted.
        assert_eq!(
            select(usize::MAX, &|_| true),
            vec![items[3].clone(), items[0].clone()]
        );
        assert_eq!(select(1, &|_| true), vec![items[0].clone()]);
        // Fees that would overflow together leave the later item out.
        let overflowing = [
            (u64::MAX, items[0].id, &items[0]),
            (1, items[3].id, &items[3]),
        ];
        assert_eq!(
            select_template(
                &overflowing,
                template(usize::MAX),
                |item: &Item| vec![&item.input],
                |item: &Item| item.size,
                |item: &Item| item.id,
                |_: &[Item]| true,
            ),
            vec![items[0].clone()]
        );
        // If the combined set were ever refused, the item-by-item selection decides instead.
        assert_eq!(
            select(usize::MAX, &|selected: &[Item]| selected.len() <= 1),
            vec![items[0].clone()]
        );
    }

    /// A pool holding `count` entries that is full by count.
    fn full(count: usize) -> Budget {
        Budget {
            count,
            max_count: count,
            bytes: 0,
            max_bytes: usize::MAX,
        }
    }

    #[test]
    fn a_full_mempool_evicts_only_for_a_higher_fee_per_byte() {
        // 10 units over 100 bytes, 10 over 200 and 30 over 100: [2; 32] pays least per byte.
        let costs = BTreeMap::from([
            ([1; 32], (10, 100)),
            ([2; 32], (10, 200)),
            ([3; 32], (30, 100)),
        ]);
        let ids = [[1; 32], [2; 32], [3; 32]];

        assert_eq!(
            evictions_for(&ids, &costs, (6, 100), full(3)),
            Some(vec![[2; 32]])
        );
        assert_eq!(evictions_for(&ids, &costs, (5, 100), full(3)), None);
        assert_eq!(evictions_for(&ids, &costs, (10, 200), full(3)), None);
        // Only the given pool is scanned.
        assert_eq!(
            evictions_for(&[[1; 32]], &costs, (11, 100), full(1)),
            Some(vec![[1; 32]])
        );
        // Equal rates evict the higher id, whatever arrived first.
        let tied = BTreeMap::from([
            ([1; 32], (10, 100)),
            ([2; 32], (20, 200)),
            ([3; 32], (30, 100)),
        ]);
        assert_eq!(
            evictions_for(&ids, &tied, (11, 100), full(3)),
            Some(vec![[2; 32]])
        );
        assert_eq!(evictions_for(&[], &costs, (1, 1), full(0)), None);
        // A pool with room evicts nothing.
        let room = Budget {
            max_count: 4,
            ..full(3)
        };
        assert_eq!(evictions_for(&ids, &costs, (1, 1), room), Some(Vec::new()));
    }

    #[test]
    fn a_mempool_full_by_bytes_evicts_until_the_candidate_fits() {
        let costs = BTreeMap::from([
            ([1; 32], (10, 100)),
            ([2; 32], (10, 200)),
            ([3; 32], (30, 100)),
        ]);
        let ids = [[1; 32], [2; 32], [3; 32]];
        let budget = |max_bytes| Budget {
            count: 3,
            max_count: 10,
            bytes: 400,
            max_bytes,
        };

        // 250 more bytes in a 500-byte pool free 150: [2; 32] alone frees 200.
        assert_eq!(
            evictions_for(&ids, &costs, (100, 250), budget(500)),
            Some(vec![[2; 32]])
        );
        // 350 more bytes need 250 freed: [2; 32], then [1; 32].
        assert_eq!(
            evictions_for(&ids, &costs, (100, 350), budget(500)),
            Some(vec![[2; 32], [1; 32]])
        );
        // Room would need [3; 32] too, which pays as much per byte, so nothing is evicted.
        assert_eq!(evictions_for(&ids, &costs, (60, 200), budget(250)), None);
        // An object larger than the whole budget never fits.
        assert_eq!(
            evictions_for(&ids, &costs, (u64::MAX, 600), budget(500)),
            None
        );
    }

    #[test]
    fn rejected_template_item_does_not_replace_an_earlier_selection() {
        let high_id = [0xff; 32];
        let low_id = [0x00; 32];
        let mut selected = vec![high_id];

        assert!(!select_canonical_if_valid(
            &mut selected,
            low_id,
            |id| *id,
            |candidate| candidate.len() <= 1,
        ));
        assert_eq!(selected, vec![high_id]);
    }

    const CANDIDATE_SECRET: [u8; 32] = [27; 32];

    /// A node whose tip lets a ticket signed by `CANDIDATE_SECRET` include a signed candidate
    /// next, with no deadline fallback due. Returns that winner and the tip timestamp.
    fn node_with_pre_deadline_winner() -> (Node<MemoryRepository>, Winner, u64) {
        let mut node = Node::open(MemoryRepository::default()).unwrap();
        let genesis_key = SigningKey::from_bytes(&GENESIS_SECRET);
        let genesis_address = address_from_public_key(&GENESIS_MINER);
        let candidate_key = SigningKey::from_bytes(&CANDIDATE_SECRET);
        let genesis_point = node.chain().tip().utxos.keys().next().unwrap().clone();

        let duration = 200;
        let budget = minimum_ticket_budget(duration, INITIAL_LEDGER_SUBSIDY).unwrap();
        let mut lottery_ticket = TicketTransaction {
            version: PROTOCOL_VERSION,
            inputs: vec![TicketInput {
                previous_output: genesis_point,
                public_key: GENESIS_MINER,
                signature: Vec::new(),
            }],
            budget,
            duration,
            mining_public_key: candidate_key.verifying_key().to_bytes(),
            lottery_seed: [43; 32],
            change: Some(Output {
                owner: genesis_address,
                value: GENESIS_REWARD - budget - 1_000,
            }),
        };
        lottery_ticket.inputs[0].signature = genesis_key
            .sign(&lottery_ticket.signing_digest(0, &[GENESIS_REWARD]).unwrap())
            .to_bytes()
            .to_vec();
        let lottery_ticket_id = lottery_ticket.id();
        node.submit_ticket(lottery_ticket).unwrap();

        let mut timestamp = chain_params().genesis_timestamp;
        let winner = loop {
            timestamp += HEARTBEAT_TARGET_INTERVAL_SECS;
            node.mine_next(timestamp, GENESIS_MINER).unwrap();
            let tip = node.chain().tip();
            assert!(tip.height < 190, "no pre-deadline win found");
            let winners = inclusion_winners(tip, tip.height + 1).unwrap();
            if winners.required.is_none()
                && let Some(winner) = winners
                    .available
                    .into_iter()
                    .find(|winner| winner.ticket_id == lottery_ticket_id)
            {
                break winner;
            }
        };
        (node, winner, timestamp)
    }

    /// The genesis key's largest output at `tip`.
    fn largest_genesis_output(tip: &ConsensusState) -> (OutPoint, Output) {
        let genesis_address = address_from_public_key(&GENESIS_MINER);
        tip.utxos
            .iter()
            .filter(|(_, output)| output.owner == genesis_address)
            .max_by_key(|(_, output)| output.value)
            .map(|(point, output)| (point.clone(), output.clone()))
            .unwrap()
    }

    /// Spends `spent` to `owner`, paying `fee`.
    fn genesis_payment(spent: &(OutPoint, Output), owner: Address, fee: Amount) -> Transaction {
        let mut transaction = Transaction {
            version: PROTOCOL_VERSION,
            inputs: vec![Input::key(spent.0.clone(), GENESIS_MINER)],
            outputs: vec![Output {
                owner,
                value: spent.1.value - fee,
            }],
        };
        *transaction.inputs[0].signature_mut() = SigningKey::from_bytes(&GENESIS_SECRET)
            .sign(&transaction.signing_digest(0, &[spent.1.value]).unwrap())
            .to_bytes()
            .to_vec();
        transaction
    }

    fn signed_candidate(winner: &Winner, transactions: Vec<Transaction>) -> Sidecar {
        let ids = transactions.iter().map(Transaction::id).collect::<Vec<_>>();
        let mut candidate = Sidecar {
            header: CandidateHeader {
                version: PROTOCOL_VERSION,
                lottery_heartbeat: winner.heartbeat,
                lottery_height: winner.heartbeat_height,
                parent_anchor: winner.parent_anchor,
                ticket_id: winner.ticket_id,
                slot: winner.slot,
                lottery_output: winner.output,
                transactions_root: merkle_root(&ids),
                signature: Vec::new(),
            },
            transactions,
        };
        candidate.header.signature = SigningKey::from_bytes(&CANDIDATE_SECRET)
            .sign(&candidate.header.signing_digest())
            .to_bytes()
            .to_vec();
        candidate
    }

    #[test]
    fn a_full_candidate_pool_refuses_new_slots_but_still_takes_better_candidates() {
        let (mut node, winner, _) = node_with_pre_deadline_winner();
        let spent = largest_genesis_output(node.chain().tip());
        let first = signed_candidate(&winner, vec![genesis_payment(&spent, [1; 32], 5_000)]);
        // Stand-ins for the candidates of other winning slots fill the pool.
        let stand_in = |index: u64| {
            let mut other = first.clone();
            other.header.slot = winner.slot + 1 + index;
            let key = (
                other.header.ticket_id,
                other.header.slot,
                other.header.parent_anchor,
            );
            (key, other)
        };
        node.pending_candidates
            .extend((0..MAX_PENDING_CANDIDATES as u64).map(stand_in));

        let error = node.submit_candidate(first.clone()).unwrap_err();
        assert_eq!(format!("{error}"), "signed Ledger candidate pool is full");

        // With room for it, the slot's candidate can later be replaced by a better one even
        // though the pool is full again.
        let (key, _) = stand_in(0);
        node.pending_candidates.remove(&key);
        assert!(node.submit_candidate(first).unwrap());
        assert_eq!(node.pending_candidates.len(), MAX_PENDING_CANDIDATES);
        let better = signed_candidate(&winner, vec![genesis_payment(&spent, [2; 32], 6_000)]);
        assert!(node.submit_candidate(better.clone()).unwrap());
        assert_eq!(node.pending_candidates.len(), MAX_PENDING_CANDIDATES);
        let kept = node
            .pending_candidates
            .get(&(winner.ticket_id, winner.slot, winner.parent_anchor))
            .unwrap();
        assert_eq!(kept.header.hash(), better.header.hash());
    }

    /// A signed candidate and a pending ticket that spend the same output are each valid against
    /// the tip, but not together. The template must leave the ticket out so mining continues.
    fn mine_past_a_ticket_conflicting_with_the_candidate(ticket_first: bool) {
        use crate::consensus::subsidy;

        let (mut node, winner, mut timestamp) = node_with_pre_deadline_winner();
        let genesis_key = SigningKey::from_bytes(&GENESIS_SECRET);
        let genesis_address = address_from_public_key(&GENESIS_MINER);
        let tip = node.chain().tip().clone();
        let spent = largest_genesis_output(&tip);
        let candidate = signed_candidate(&winner, vec![genesis_payment(&spent, [41; 32], 5_000)]);
        let (spent, spent_output) = spent;

        let ticket_budget =
            minimum_ticket_budget(1, subsidy(tip.ledger_blocks, tip.minted).unwrap()).unwrap();
        let mut conflicting_ticket = TicketTransaction {
            version: PROTOCOL_VERSION,
            inputs: vec![TicketInput {
                previous_output: spent,
                public_key: GENESIS_MINER,
                signature: Vec::new(),
            }],
            budget: ticket_budget,
            duration: 1,
            mining_public_key: [42; 32],
            lottery_seed: [44; 32],
            change: Some(Output {
                owner: genesis_address,
                value: spent_output.value - ticket_budget - 1_000,
            }),
        };
        conflicting_ticket.inputs[0].signature = genesis_key
            .sign(
                &conflicting_ticket
                    .signing_digest(0, &[spent_output.value])
                    .unwrap(),
            )
            .to_bytes()
            .to_vec();

        if ticket_first {
            node.submit_ticket(conflicting_ticket).unwrap();
            assert!(node.submit_candidate(candidate).unwrap());
        } else {
            assert!(node.submit_candidate(candidate).unwrap());
            node.submit_ticket(conflicting_ticket).unwrap();
        }

        timestamp += HEARTBEAT_TARGET_INTERVAL_SECS;
        let block = node.mine_next(timestamp, GENESIS_MINER).unwrap();
        assert!(
            block
                .sidecar
                .is_some_and(|sidecar| sidecar.transactions.len() == 1)
        );
        assert!(block.tickets.is_empty());
        assert_eq!(node.chain().tip().height, tip.height + 1);
    }

    #[test]
    fn one_candidate_per_winning_slot_keeps_the_highest_fee_then_the_lowest_hash() {
        let (mut node, winner, timestamp) = node_with_pre_deadline_winner();
        let spent = largest_genesis_output(node.chain().tip());
        let candidate = |owner: u8, fee: Amount| {
            signed_candidate(&winner, vec![genesis_payment(&spent, [owner; 32], fee)])
        };
        let kept = |node: &Node<MemoryRepository>| {
            assert_eq!(node.pending_candidates.len(), 1);
            node.pending_candidates
                .values()
                .next()
                .unwrap()
                .header
                .hash()
        };

        let low = candidate(1, 5_000);
        let high = candidate(2, 6_000);
        assert!(node.submit_candidate(low.clone()).unwrap());
        assert!(node.submit_candidate(high.clone()).unwrap());
        assert_eq!(kept(&node), high.header.hash());
        assert!(!node.submit_candidate(low).unwrap());
        assert!(!node.submit_candidate(high.clone()).unwrap());
        assert_eq!(kept(&node), high.header.hash());

        // At equal fees the lower candidate hash wins, whichever arrives first.
        let (lower, higher) = {
            let (left, right) = (candidate(3, 7_000), candidate(4, 7_000));
            if left.header.hash() < right.header.hash() {
                (left, right)
            } else {
                (right, left)
            }
        };
        for (first, second) in [(&lower, &higher), (&higher, &lower)] {
            let (mut fresh, fresh_winner, _) = node_with_pre_deadline_winner();
            assert_eq!(fresh_winner, winner);
            assert!(fresh.submit_candidate(first.clone()).unwrap());
            assert_eq!(
                fresh.submit_candidate(second.clone()).unwrap(),
                *second == lower
            );
            assert_eq!(kept(&fresh), lower.header.hash());
        }

        // The kept candidate is the one a template carries.
        assert!(node.submit_candidate(lower.clone()).unwrap());
        let block = node
            .mine_next(timestamp + HEARTBEAT_TARGET_INTERVAL_SECS, GENESIS_MINER)
            .unwrap();
        assert_eq!(block.header.candidate_hash, Some(lower.header.hash()));
    }

    #[test]
    fn template_skips_a_ticket_that_spends_a_candidate_input_submitted_before_it() {
        mine_past_a_ticket_conflicting_with_the_candidate(false);
    }

    #[test]
    fn template_skips_a_ticket_that_spends_a_candidate_input_submitted_after_it() {
        mine_past_a_ticket_conflicting_with_the_candidate(true);
    }

    #[test]
    fn a_block_filling_transaction_must_outbid_all_it_displaces_together() {
        let (mut node, winner, _) = node_with_pre_deadline_winner();
        let genesis_address = address_from_public_key(&GENESIS_MINER);
        let coins = node
            .chain()
            .tip()
            .utxos
            .iter()
            .filter(|(_, output)| output.owner == genesis_address && output.value > 50_000)
            .map(|(point, output)| (point.clone(), output.clone()))
            .take(4)
            .collect::<Vec<_>>();
        let mut large = genesis_payment(&coins[0], [52; 32], 2_000);
        let filler = (MAX_LEDGER_TRANSACTION_BYTES - large.canonical_size()) / 40;
        large.outputs[0].value -= filler as u64;
        large.outputs.extend(vec![
            Output {
                owner: [53; 32],
                value: 1,
            };
            filler
        ]);
        let digest = large.signing_digest(0, &[coins[0].1.value]).unwrap();
        *large.inputs[0].signature_mut() = SigningKey::from_bytes(&GENESIS_SECRET)
            .sign(&digest)
            .to_bytes()
            .to_vec();
        node.resubmit_transaction(large.clone()).unwrap();
        let selected = |node: &Node<MemoryRepository>| {
            node.select_ledger_transactions(winner.heartbeat_height)
                .iter()
                .map(Transaction::id)
                .collect::<BTreeSet<_>>()
        };

        // Together 1,800: the large transaction is worth more to the winner.
        let mut small = BTreeSet::new();
        for (index, coin) in coins[1..3].iter().enumerate() {
            let payment = genesis_payment(coin, [60 + index as u8; 32], 900);
            small.insert(payment.id());
            node.submit_transaction(payment).unwrap();
        }
        assert_eq!(selected(&node), BTreeSet::from([large.id()]));

        // A third makes it 2,700, although each still pays less than the large one.
        let payment = genesis_payment(&coins[3], [63; 32], 900);
        small.insert(payment.id());
        node.submit_transaction(payment).unwrap();
        assert_eq!(selected(&node), small);
    }
}
