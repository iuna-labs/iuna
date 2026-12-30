//! HTTP API for operator screens.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, bail};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use getrandom::getrandom;
use num_bigint::BigUint;
use num_traits::ToPrimitive;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    adapters::{
        consensus_index_html::INDEX_HTML,
        consensus_local_state::{self, MiningPreference, P2pPreference, PoolPreference},
        consensus_network::{
            ConnectedPeer, ConsensusRelay, P2pAdvertisement, PeerAddress, PeerRegistry, PeerTarget,
            SharedConsensusNode,
        },
        consensus_ui_store::{
            ConsensusUiStore, UiHeartbeat, UiLeaderboards, UiMetric, UiMiningSummary, WalletRewards,
        },
        consensus_wallet_store,
        stratum_pool::{PoolHandle, PoolView},
    },
    app::{
        consensus_node::{ChainRepository, HtlcStatus, Node},
        mining_policy::{automatic_ticket_budget, other_active_ticket_weight},
        pool_policy::PoolMode,
        wallet_commands::{
            HtlcSpend, MAX_HTLC_TIMEOUT_HEARTBEATS, TicketParameters, TransferLimit,
            WALLET_ADDRESS_SCAN_LIMIT, Wallet,
        },
    },
    consensus::{
        Address, Amount, Chain, Condition, ConsensusError, ConsensusState, GENESIS_MINER,
        GENESIS_REWARD, HEARTBEAT_TARGET_INTERVAL_SECS, Hash, HeartbeatBlock, HtlcCondition,
        KeyRef, LEDGER_TARGET_INTERVAL_HEARTBEATS, MAX_TARGET, MAX_TICKET_DURATION, OutPoint,
        PayoutBreakdown, PublicKey, REWARD_SHARE_DENOMINATOR, RewardShare, TicketTransaction,
        Transaction, Witness, address_from_public_key, block_payouts, chain_params,
        heartbeat_payout_id, heartbeat_payout_outputs, ledger_settlement_id, minimum_ticket_budget,
        sidecar_winner, split_transaction_fees, subsidy, tagged_hash, ticket_fee,
        ticket_input_state, ticket_lifecycle_length,
    },
};

#[derive(Clone)]
pub struct ConsensusHttpState {
    pub node_instance_id: String,
    pub node: SharedConsensusNode,
    pub ui_store: ConsensusUiStore,
    pub wallet: Arc<RwLock<WalletState>>,
    pub operator_token_hash: Option<[u8; 32]>,
    pub trusted_management: bool,
    pub relay: Option<ConsensusRelay>,
    pub peers: PeerRegistry,
    pub heartbeat_mining: Arc<AtomicBool>,
    pub heartbeat_mining_workers: Arc<AtomicUsize>,
    pub heartbeat_hashes: Arc<AtomicU64>,
    pub ledger_mining: Arc<AtomicBool>,
    pub ledger_last_ticket_height: Arc<AtomicU64>,
    pub p2p_preference: Arc<RwLock<P2pPreference>>,
    pub p2p_preference_path: PathBuf,
    pub p2p_runtime_addr: SocketAddr,
    pub p2p_command_line_override: bool,
    pub p2p_advertisement: P2pAdvertisement,
    pub pool: PoolHandle,
}

pub struct WalletState {
    pub path: PathBuf,
    pub unlocked: Option<Arc<Wallet>>,
    pub public_key: Option<[u8; 32]>,
}

#[derive(Debug, Serialize)]
pub struct OperatorStatus {
    pub app_version: &'static str,
    pub network: &'static str,
    /// The name people see for `network`, the frozen wire identifier.
    pub network_name: &'static str,
    pub node_instance_id: String,
    pub heartbeat_height: u64,
    pub tip_hash: String,
    pub ledger_blocks: u64,
    pub minted: u64,
    pub tracked_mining_tickets: usize,
    pub utxos: usize,
    pub pending_ledger_transactions: usize,
    pub pending_mining_tickets: usize,
    /// Whether this node has a wallet, locked or not.
    pub wallet_exists: bool,
    /// The wallet fields below are reported only while the wallet is unlocked: a locked wallet
    /// reveals nothing about its keys, funds or mining power.
    pub wallet_public_key: Option<String>,
    pub wallet_receive_address: Option<String>,
    pub wallet_balance: Option<u64>,
    pub wallet_spendable_balance: Option<u64>,
    pub wallet_utxos: Option<usize>,
    pub wallet_spendable_utxos: Option<usize>,
    /// The most one Ledger transaction can send, which "Max" uses once a wallet holds more
    /// spendable outputs than one transaction can spend.
    pub wallet_transfer_limit: Option<TransferLimitView>,
    pub wallet_unlocked: bool,
    pub management_enabled: bool,
    /// Management needs `Authorization: Bearer <operator token>`; otherwise it is open to the
    /// node's own same-origin local interface.
    pub management_requires_token: bool,
    pub heartbeat_mining_enabled: bool,
    pub heartbeat_mining_workers: usize,
    pub heartbeat_mining_max_workers: usize,
    /// Cumulative nonces attempted by this node since process start.
    pub heartbeat_hashes: u64,
    /// Proof-of-Expenditure weight owned by this node's wallet in the next Heartbeat's lottery.
    pub ledger_ticket_power: Option<u64>,
    /// Proof-of-Expenditure weight of every ticket in the next Heartbeat's lottery. Each active
    /// ticket wins a Heartbeat with probability weight / (10 × this total).
    pub active_ticket_weight: u64,
    /// The subsidy the next Ledger block pays its winner, before transaction fees.
    pub next_ledger_reward: u64,
    pub heartbeat_target_seconds: u64,
    pub ledger_target_heartbeats: u64,
    pub ledger_mining_enabled: bool,
    pub ledger_last_ticket_height: Option<u64>,
    pub connected_peers: usize,
    pub p2p: P2pSettingsView,
    pub target: String,
    pub difficulty: String,
    /// Easiest allowed target (difficulty 1), so clients can chart difficulty per block.
    pub pow_limit: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct P2pSettingsView {
    pub public_enabled: bool,
    pub bind_port: u16,
    pub public_address: Option<String>,
    pub runtime_address: String,
    pub runtime_public: bool,
    pub restart_required: bool,
    pub command_line_override: bool,
}

/// New pool settings. The fee is in basis points: 150 is 1.5%.
#[derive(Debug, Deserialize)]
pub struct PoolSettingsRequest {
    pub enabled: bool,
    pub port: u16,
    #[serde(default)]
    pub mode: PoolMode,
    pub fee_basis_points: u16,
    /// Kept as it is when left out.
    #[serde(default)]
    pub payout_threshold: Option<Amount>,
    /// Units FPPS payouts may exceed the pool's earnings by in 24 hours. Left out it stays as it is; `null` is no limit.
    #[serde(default, deserialize_with = "given")]
    pub daily_loss_limit: Option<Option<Amount>>,
    /// The public status page's port. Left out it stays as it is; `null` switches the page off.
    #[serde(default, deserialize_with = "given")]
    pub stats_port: Option<Option<u16>>,
}

/// Lets held FPPS payouts go on: those of one address in hex, or without one lifts the hold on
/// all payouts. A misspelled field is refused, as it would otherwise mean the latter.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolReleaseRequest {
    #[serde(default)]
    pub address: Option<String>,
}

/// Tells a field that is `null` from one that is left out.
fn given<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize)]
pub struct P2pSettingsRequest {
    pub public_enabled: bool,
    pub bind_port: u16,
    #[serde(default)]
    pub public_address: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct WalletAddressView {
    /// `mining`, `receive` or `change`.
    pub kind: &'static str,
    pub index: Option<u32>,
    pub address: String,
    pub used: bool,
    pub current: bool,
}

#[derive(Debug, Serialize)]
pub struct WalletAddressesView {
    pub addresses: Vec<WalletAddressView>,
}

#[derive(Debug, Deserialize)]
pub struct LedgerTransactionRequest {
    pub recipient: String,
    pub amount: u64,
    pub fee: u64,
}

/// An HTLC condition in API form: hashes and Ed25519 public keys as hex.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HtlcConditionJson {
    pub payment_hash: String,
    pub recipient: String,
    pub refund: String,
    pub timeout_height: u64,
}

impl HtlcConditionJson {
    fn from_condition(condition: &HtlcCondition) -> Self {
        Self {
            payment_hash: hex(&condition.payment_hash),
            recipient: hex(&condition.recipient.public_key),
            refund: hex(&condition.refund.public_key),
            timeout_height: condition.timeout_height,
        }
    }

    fn to_condition(&self) -> Result<HtlcCondition> {
        Ok(HtlcCondition {
            payment_hash: decode_hex_32(&self.payment_hash, "payment hash")?,
            recipient: KeyRef::ed25519(decode_hex_32(&self.recipient, "recipient key")?),
            refund: KeyRef::ed25519(decode_hex_32(&self.refund, "refund key")?),
            timeout_height: self.timeout_height,
        })
    }
}

#[derive(Debug, Deserialize)]
pub struct SwapKeyRequest {
    pub payment_hash: String,
}

#[derive(Debug, Serialize)]
pub struct SwapKeyResponse {
    pub public_key: String,
}

#[derive(Debug, Deserialize)]
pub struct HtlcLockRequest {
    pub payment_hash: String,
    /// The counterparty's Ed25519 key, which claims the HTLC with the preimage.
    pub recipient: String,
    pub timeout_height: u64,
    pub amount: u64,
    pub fee: u64,
}

#[derive(Debug, Serialize)]
pub struct HtlcLockResponse {
    pub id: String,
    pub fee: u64,
    pub output_index: u32,
    pub address: String,
    /// Keep this: an HTLC can only be spent by revealing its condition, and the condition names
    /// the counterparty's key, which the seed cannot restore.
    pub condition: HtlcConditionJson,
}

#[derive(Debug, Deserialize)]
pub struct HtlcSpendRequest {
    pub transaction_id: String,
    pub output_index: u32,
    pub condition: HtlcConditionJson,
    /// Required to claim; refunds take none.
    #[serde(default)]
    pub preimage: Option<String>,
    pub fee: u64,
}

#[derive(Debug, Deserialize)]
pub struct HtlcStatusQuery {
    /// The Heartbeat height at which the HTLC was locked; spends are searched from there on, at
    /// most [`MAX_HTLC_STATUS_SEARCH`] Heartbeats back. Left out, the search covers that whole
    /// window: correct for any lock, only slower.
    #[serde(default)]
    pub from_height: u64,
}

/// How far back a status lookup searches blocks for a spend, as it walks them under the node lock.
/// The wallet's longest HTLC timeout plus as much again, so a refund made long after the timeout
/// is still found; an older spend reads as not found.
const MAX_HTLC_STATUS_SEARCH: u64 = 2 * MAX_HTLC_TIMEOUT_HEARTBEATS;

#[derive(Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum HtlcStatusView {
    Unspent {
        owner: String,
        value: u64,
    },
    LockPending {
        owner: String,
        value: u64,
    },
    Pending {
        transaction_id: String,
        branch: &'static str,
        preimage: Option<String>,
    },
    Spent {
        transaction_id: String,
        heartbeat_height: u64,
        branch: &'static str,
        preimage: Option<String>,
    },
    NotFound,
}

impl HtlcStatusView {
    fn branch(witness: &Witness) -> (&'static str, Option<String>) {
        match witness {
            Witness::Key { .. } => ("key", None),
            Witness::HtlcClaim { preimage, .. } => ("claim", Some(hex(preimage))),
            Witness::HtlcRefund { .. } => ("refund", None),
        }
    }

    fn from_status(status: HtlcStatus) -> Self {
        match status {
            HtlcStatus::Unspent { owner, value } => Self::Unspent {
                owner: hex(&owner),
                value,
            },
            HtlcStatus::LockPending { owner, value } => Self::LockPending {
                owner: hex(&owner),
                value,
            },
            HtlcStatus::Pending {
                transaction_id,
                witness,
            } => {
                let (branch, preimage) = Self::branch(&witness);
                Self::Pending {
                    transaction_id: hex(&transaction_id),
                    branch,
                    preimage,
                }
            }
            HtlcStatus::Spent {
                transaction_id,
                heartbeat_height,
                witness,
            } => {
                let (branch, preimage) = Self::branch(&witness);
                Self::Spent {
                    transaction_id: hex(&transaction_id),
                    heartbeat_height,
                    branch,
                    preimage,
                }
            }
            HtlcStatus::NotFound => Self::NotFound,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct MiningTicketRequest {
    pub budget: u64,
    pub duration: u64,
    pub fee: u64,
}

#[derive(Debug, Deserialize)]
pub struct HeartbeatMiningRequest {
    pub enabled: bool,
    #[serde(default = "default_mining_workers")]
    pub workers: usize,
}

#[derive(Debug, Serialize)]
pub struct HeartbeatMiningResponse {
    pub enabled: bool,
    pub workers: usize,
    pub bootstrap_ticket_submitted: bool,
}

#[derive(Debug, Deserialize)]
pub struct LedgerMiningRequest {
    pub enabled: bool,
}

#[derive(Debug, Serialize)]
pub struct LedgerMiningResponse {
    pub enabled: bool,
}

const MINING_WORKER_HARD_LIMIT: usize = 256;

fn default_mining_workers() -> usize {
    1
}

fn max_mining_workers() -> usize {
    MINING_WORKER_HARD_LIMIT
}

#[derive(Debug, Deserialize)]
pub struct MiningTicketQuoteQuery {
    pub duration: u64,
}

#[derive(Debug, Deserialize)]
pub struct WalletAccessRequest {
    pub password: String,
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default)]
    pub recovery_phrase: Option<String>,
    /// Required only for `change_password`.
    #[serde(default)]
    pub new_password: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct WalletAccessResponse {
    pub created: bool,
    pub public_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_phrase: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct PublicWalletUtxo {
    pub transaction_id: String,
    pub output_index: u32,
    pub value: u64,
    pub reserved: bool,
}

#[derive(Debug, Serialize)]
pub struct PublicWalletView {
    pub network: &'static str,
    /// The name people see for `network`, the frozen wire identifier.
    pub network_name: &'static str,
    pub heartbeat_height: u64,
    pub tip_timestamp: u64,
    pub tip_hash: String,
    pub ledger_blocks: u64,
    pub address: String,
    /// True even if every output ever sent here has since been spent.
    pub used: bool,
    pub balance: u64,
    pub spendable_balance: u64,
    pub utxos: Vec<PublicWalletUtxo>,
    /// Ledger transactions in this node's mempool that spend outputs of this wallet.
    pub pending_transaction_ids: Vec<String>,
    /// Balances always cover every output; the list stops at `MAX_PUBLIC_WALLET_UTXOS`.
    pub utxos_truncated: bool,
    /// Offset for the next stable page of outputs at this Heartbeat tip.
    pub next_utxo_offset: Option<usize>,
}

/// One address in a [`PublicWalletAddressesView`]: enough for a deterministic wallet to find its
/// used addresses and balance without fetching the outputs of every empty one.
#[derive(Debug, Serialize)]
pub struct PublicWalletAddressSummary {
    pub address: String,
    /// True even if every output ever sent here has since been spent.
    pub used: bool,
    pub balance: u64,
    pub spendable_balance: u64,
    pub utxo_count: usize,
}

#[derive(Debug, Serialize)]
pub struct PublicWalletAddressesView {
    pub network: &'static str,
    /// The name people see for `network`, the frozen wire identifier.
    pub network_name: &'static str,
    pub heartbeat_height: u64,
    pub tip_timestamp: u64,
    pub tip_hash: String,
    pub ledger_blocks: u64,
    /// In request order.
    pub addresses: Vec<PublicWalletAddressSummary>,
    /// Ledger transactions in this node's mempool that spend outputs of any requested address.
    pub pending_transaction_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct PublicWalletAddressesRequest {
    pub addresses: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct PublicWalletActivityRequest {
    pub addresses: Vec<String>,
    pub public_key: String,
    #[serde(default)]
    pub before_height: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct PublicWalletActivityView {
    pub heartbeat_height: u64,
    pub tip_timestamp: u64,
    pub tip_hash: String,
    pub scanned_heartbeats: u64,
    pub pending: Vec<WalletActivityItem>,
    pub confirmed: Vec<WalletActivityItem>,
    pub next_before_height: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct WalletMiningSummaryQuery {
    #[serde(default)]
    pub window: PublicStatsWindow,
}

#[derive(Debug, Serialize)]
pub struct WalletMiningSummaryView {
    pub public_key: String,
    pub window: PublicStatsWindow,
    #[serde(flatten)]
    pub summary: UiMiningSummary,
}

#[derive(Debug, Default, Deserialize)]
pub struct WalletActivityQuery {
    #[serde(default)]
    pub before_height: Option<u64>,
}

/// How many entries each public statistics ranking lists.
const PUBLIC_STATS_RANKING_LIMIT: usize = 25;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicStatsWindow {
    Hour,
    #[default]
    Day,
    Week,
    All,
}

impl PublicStatsWindow {
    fn heartbeats(self) -> Option<u64> {
        let per_hour = 3_600 / HEARTBEAT_TARGET_INTERVAL_SECS;
        match self {
            Self::Hour => Some(per_hour),
            Self::Day => Some(24 * per_hour),
            Self::Week => Some(7 * 24 * per_hour),
            Self::All => None,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct PublicStatsQuery {
    #[serde(default)]
    pub window: PublicStatsWindow,
}

/// Public network statistics and rankings. Mining rankings cover the requested window of
/// projected Heartbeats; balances and tickets describe the current tip.
#[derive(Debug, Serialize)]
pub struct PublicStatsView {
    pub network: &'static str,
    /// The name people see for `network`, the frozen wire identifier.
    pub network_name: &'static str,
    pub app_version: &'static str,
    pub heartbeat_height: u64,
    pub tip_hash: String,
    pub tip_timestamp: u64,
    pub ledger_blocks: u64,
    pub minted: u64,
    pub utxos: usize,
    pub holders: usize,
    pub tracked_tickets: usize,
    pub active_tickets: usize,
    pub active_ticket_weight: u64,
    pub locked_budget: u64,
    pub window: PublicStatsWindow,
    pub mining: UiLeaderboards,
    pub balances: Vec<PublicBalanceRank>,
    pub tickets: Vec<PublicTicketRank>,
}

#[derive(Debug, Serialize)]
pub struct PublicBalanceRank {
    pub address: String,
    pub amount: u64,
    pub outputs: usize,
}

/// The tracked tickets of one mining key at the tip.
#[derive(Debug, Default, Serialize)]
pub struct PublicTicketRank {
    pub address: String,
    pub tickets: usize,
    pub active_tickets: usize,
    /// Lottery weight in the tip's slot.
    pub weight: u64,
    /// Budget still to be paid out to Heartbeat miners.
    pub locked: u64,
}

#[derive(Debug, Default, Deserialize)]
pub struct PublicWalletQuery {
    #[serde(default)]
    pub utxo_offset: usize,
}

#[derive(Debug, Serialize)]
pub struct TransferLimitView {
    /// How many of the largest spendable outputs one transaction to a single recipient holds.
    pub inputs: usize,
    /// Their total value: the most such a transaction can move, fee included.
    pub value: u64,
    /// The relay minimum fee for that transaction.
    pub minimum_fee: u64,
}

impl From<TransferLimit> for TransferLimitView {
    fn from(limit: TransferLimit) -> Self {
        Self {
            inputs: limit.inputs,
            value: limit.value,
            minimum_fee: limit.minimum_fee,
        }
    }
}

/// One page of the node wallet's unspent outputs, largest first, the order transfers spend them.
#[derive(Debug, Serialize)]
pub struct WalletUtxosView {
    pub public_key: String,
    pub tip_hash: String,
    pub total: usize,
    pub utxos: Vec<PublicWalletUtxo>,
    pub next_offset: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct WalletUtxosQuery {
    #[serde(default)]
    pub offset: usize,
    #[serde(default = "default_wallet_utxo_page")]
    pub limit: usize,
}

fn default_wallet_utxo_page() -> usize {
    WALLET_UTXO_PAGE
}

#[derive(Debug, Serialize)]
pub struct WalletActivityView {
    pub public_key: String,
    pub tip_hash: String,
    pub scanned_heartbeats: u64,
    pub pending: Vec<WalletActivityItem>,
    pub confirmed: Vec<WalletActivityItem>,
    pub next_before_height: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct WalletActivityItem {
    /// `sent`, `received`, `self`, `ticket`, `heartbeat_reward` or `ledger_reward`.
    pub kind: &'static str,
    pub id: String,
    pub heartbeat_height: Option<u64>,
    pub timestamp: Option<u64>,
    /// Value leaving the wallet (sent, ticket budget) or arriving in it (received, self).
    pub amount: u64,
    pub counterparty: Option<String>,
}

/// Activity pages use Heartbeat boundaries, so no event at a busy height can be skipped.
const WALLET_ACTIVITY_PAGE_HEARTBEATS: u64 = 200;
/// The UI polls the mempool constantly and shows a strip; the status holds the full counts.
const MEMPOOL_PREVIEW_ITEMS: usize = 200;

/// Bounds the public response size; such a wallet can still spend by consolidating outputs.
const MAX_PUBLIC_WALLET_UTXOS: usize = 1_000;
/// The node wallet's UTXO list loads in pages of this size, and never more than
/// `MAX_PUBLIC_WALLET_UTXOS` at once.
const WALLET_UTXO_PAGE: usize = 200;
/// Fits the stable root address plus one 20-address gap window of both wallet branches.
const MAX_PUBLIC_WALLET_ADDRESSES: usize = 64;
/// Activity needs the complete discovered address set so change is part of the balance delta.
/// Keep this aligned with the wallet keyring: the stable root plus both derived branches.
const MAX_PUBLIC_WALLET_ACTIVITY_ADDRESSES: usize = 1 + 2 * WALLET_ADDRESS_SCAN_LIMIT as usize;
/// JSON represents fixed-size byte arrays as decimal lists and is substantially larger than the
/// consensus encoding. This still bounds unauthenticated request memory while allowing a wallet
/// page of 1,000 outputs to be consolidated in one otherwise-valid transaction.
const MAX_PUBLIC_TRANSACTION_JSON_BYTES: usize = 1024 * 1024;

#[derive(Debug, Deserialize, Serialize)]
pub struct BlockInputView {
    pub transaction_id: String,
    pub output_index: u32,
    /// The key that signed this input. For an HTLC spend that is the claim or refund key, which
    /// did not own the output: `owner` did.
    pub public_key: String,
    pub signature: String,
    pub value: Option<u64>,
    /// The owner address of the spent output. Absent in details stored before HTLCs existed,
    /// where it is always the address of `public_key`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// For an HTLC spend: `claim` or `refund`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub htlc_branch: Option<String>,
    /// The preimage an HTLC claim revealed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preimage: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct BlockOutputView {
    pub owner: String,
    pub value: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct TicketPurchaseView {
    pub id: String,
    pub version: u16,
    pub budget: u64,
    pub duration: u64,
    pub lifecycle_heartbeats: u64,
    pub fee: Option<u64>,
    /// The Heartbeat miner that received the inclusion fee.
    pub fee_recipient: String,
    pub mining_public_key: String,
    pub lottery_seed: String,
    pub inputs: Vec<BlockInputView>,
    pub change: Option<BlockOutputView>,
}

/// One recipient's part of a transaction fee. `owner` is unknown until the transaction is mined.
#[derive(Debug, Deserialize, Serialize)]
pub struct FeeShareView {
    pub value: u64,
    pub owner: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct FeeSplitView {
    pub heartbeat_miner: FeeShareView,
    pub ledger_winner: FeeShareView,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct LedgerTransactionView {
    pub id: String,
    pub version: u16,
    pub inputs: Vec<BlockInputView>,
    pub outputs: Vec<BlockOutputView>,
    pub total_output: u64,
    pub fee: Option<u64>,
    /// In a block the shares sum exactly to the block's paid fees, see `block_fee_split`. In the
    /// mempool this is the transaction's own split, which block rounding can shift by one unit.
    pub fee_split: Option<FeeSplitView>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct LedgerBlockView {
    pub candidate_hash: String,
    pub candidate_signature: Option<String>,
    pub deadline_fallback: bool,
    pub winning_ticket_id: String,
    pub lottery_heartbeat: String,
    pub lottery_height: u64,
    pub slot: u64,
    pub transactions: Vec<LedgerTransactionView>,
}

#[derive(Debug, Serialize)]
pub struct MempoolView {
    pub ledger_transactions: Vec<MempoolTransactionSummary>,
    pub mining_tickets: Vec<MempoolTicketSummary>,
}

#[derive(Debug, Serialize)]
pub struct MempoolTransactionSummary {
    pub id: String,
    pub version: u16,
    pub input_count: usize,
    pub output_count: usize,
    pub total_output: u64,
    pub fee: Option<u64>,
    pub fee_split: Option<FeeSplitView>,
}

#[derive(Debug, Serialize)]
pub struct MempoolTicketSummary {
    pub id: String,
    pub version: u16,
    pub budget: u64,
    pub duration: u64,
    pub lifecycle_heartbeats: u64,
    pub fee: Option<u64>,
    pub mining_public_key: String,
}

/// Full detail of one mempool item, including inputs and signatures.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum MempoolItemView {
    Transaction(LedgerTransactionView),
    Ticket(MempoolTicketView),
}

#[derive(Debug, Serialize)]
pub struct MempoolTicketView {
    pub id: String,
    pub version: u16,
    pub budget: u64,
    pub duration: u64,
    pub lifecycle_heartbeats: u64,
    pub fee: Option<u64>,
    pub mining_public_key: String,
    pub lottery_seed: String,
    pub inputs: Vec<BlockInputView>,
    pub change: Option<BlockOutputView>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct BlockDetailView {
    pub block_hash: String,
    pub height: u64,
    pub rewards: BlockRewardsView,
    pub tickets: Vec<TicketPurchaseView>,
    pub ledger: Option<LedgerBlockView>,
    /// The addresses the header pays part of the Heartbeat payout, as a pool names its miners.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reward_split: Vec<RewardShareView>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RewardShareView {
    pub address: String,
    pub basis_points: u16,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct BlockRewardsView {
    pub heartbeat: HeartbeatRewardView,
    pub ledger: Option<LedgerRewardView>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct HeartbeatRewardView {
    pub total: u64,
    pub ledger_transaction_fees: u64,
    pub ticket_inclusion_fees: u64,
    pub expenditure: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct LedgerRewardView {
    pub total: u64,
    pub subsidy: u64,
    pub ledger_transaction_fees: u64,
}

/// A reward has no signed transaction. Its inputs are the block's fees and payouts it collects,
/// and its outputs are the UTXOs consensus credits to `owner` under a derived transaction ID.
#[derive(Debug, Serialize)]
pub struct BlockRewardBreakdownView {
    pub block_hash: String,
    pub height: u64,
    pub heartbeat: RewardBreakdownView,
    pub ledger: Option<RewardBreakdownView>,
}

#[derive(Debug, Serialize)]
pub struct RewardBreakdownView {
    pub total: u64,
    /// The paid address; unknown for a Ledger winner whose ticket left the kept state.
    pub owner: Option<String>,
    pub inputs: Vec<RewardInputView>,
    /// Empty when the amounts are unknown, for instance without the parent state.
    pub outputs: Vec<RewardOutputView>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RewardOutputView {
    /// `heartbeat_payout`, `subsidy` or `ledger_fee_share`.
    pub source: &'static str,
    pub transaction_id: String,
    pub output_index: u32,
    pub owner: Option<String>,
    pub value: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct RewardInputView {
    /// `ledger_fee_share`, `inclusion_fee`, `expenditure` or `subsidy`.
    pub source: &'static str,
    /// The transaction or ticket paying this part; absent for a block-wide amount.
    pub id: Option<String>,
    pub value: u64,
}

#[derive(Debug, Serialize)]
pub struct MiningTicketQuote {
    pub duration: u64,
    pub current_next_ledger_reward: u64,
    pub current_minimum_budget: u64,
    pub minimum_budget_after_same_heartbeat_ledger: u64,
    pub recommended_budget: u64,
    pub automatic_budget: Option<u64>,
    pub other_active_ticket_weight: u64,
    pub heartbeat_target_seconds: u64,
    pub ledger_target_heartbeats: u64,
}

#[derive(Debug, Serialize)]
pub struct SubmissionResponse {
    pub id: String,
    pub fee: u64,
}

#[derive(Debug, Serialize)]
pub struct MinedHeartbeatResponse {
    pub hash: String,
    pub height: u64,
}

#[derive(Debug, Serialize)]
struct ApiError {
    error: String,
}

type ApiResult<T> = std::result::Result<Json<T>, (StatusCode, Json<ApiError>)>;
type ApiErrorResponse = (StatusCode, Json<ApiError>);

/// The operator router for a listener on `address`. On a loopback listener every request must
/// name a loopback Host: a DNS-rebound page reaches the same socket but sends its own host name,
/// and reads carry no token.
/// A listener that serves management without a token only answers requests naming a loopback
/// host. Behind a published container port, such as the local testnet's, the browser still sends
/// one; a DNS-rebound page does not, and would otherwise read the unlocked wallet's data.
/// Any other listener answers a Host that is an IP address, `localhost`, or one of
/// `allowed_hosts`, such as the name an ingress serves it under. Rebinding needs a host name the
/// attacker controls, so an address typed into the browser is safe and every other name is refused.
pub fn operator_router(
    state: ConsensusHttpState,
    address: SocketAddr,
    allowed_hosts: &[String],
) -> Router {
    let local_only = address.ip().is_loopback() || state.trusted_management;
    let router = router(state);
    if local_only {
        router.layer(middleware::from_fn(require_loopback_host))
    } else {
        let allowed = Arc::new(
            allowed_hosts
                .iter()
                .map(|host| host.to_ascii_lowercase())
                .collect::<BTreeSet<_>>(),
        );
        // Logged once, so an operator sees why a name stopped working without a flood of lines.
        let logged = Arc::new(AtomicBool::new(false));
        router.layer(middleware::from_fn(move |request: Request, next: Next| {
            let allowed = allowed.clone();
            let logged = logged.clone();
            async move {
                let host = request_host(&request);
                let known = host.is_some_and(|host| {
                    let name = host_name(host);
                    is_address_or_localhost(name) || allowed.contains(&name.to_ascii_lowercase())
                });
                if known {
                    next.run(request).await
                } else {
                    if !logged.swap(true, Ordering::Relaxed) {
                        eprintln!(
                            "refusing HTTP requests for host {:?}; serve a host name with \
                             --http-host NAME (further refusals are not logged)",
                            host.unwrap_or("")
                        );
                    }
                    StatusCode::FORBIDDEN.into_response()
                }
            }
        }))
    }
}

async fn require_loopback_host(request: Request, next: Next) -> Response {
    if request_host(&request).is_some_and(is_loopback_host) {
        next.run(request).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

/// The Host header, or the URI authority of an HTTP/2 request that carries none.
fn request_host(request: &Request) -> Option<&str> {
    request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .or_else(|| {
            request
                .uri()
                .authority()
                .map(|authority| authority.as_str())
        })
}

/// The host part of a Host value, without its port.
fn host_name(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((name, port))
            if !name.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            name
        }
        _ => host,
    }
}

fn host_ip(name: &str) -> Option<IpAddr> {
    match name
        .strip_prefix('[')
        .and_then(|name| name.strip_suffix(']'))
    {
        Some(inner) => inner.parse::<Ipv6Addr>().ok().map(IpAddr::V6),
        None => name.parse::<std::net::Ipv4Addr>().ok().map(IpAddr::V4),
    }
}

fn is_address_or_localhost(name: &str) -> bool {
    name.eq_ignore_ascii_case("localhost") || host_ip(name).is_some()
}

fn is_loopback_host(host: &str) -> bool {
    let name = host_name(host);
    name.eq_ignore_ascii_case("localhost") || host_ip(name).is_some_and(|ip| ip.is_loopback())
}

pub fn router(state: ConsensusHttpState) -> Router {
    let management = Router::new()
        .route("/api/wallet", post(access_wallet))
        .route("/api/wallet/addresses", post(wallet_addresses))
        .route("/api/ledger-transactions", post(submit_transaction))
        .route("/api/wallet/swap-key", post(swap_key))
        .route("/api/wallet/htlc", post(lock_htlc))
        .route("/api/wallet/htlc/claim", post(claim_htlc))
        .route("/api/wallet/htlc/refund", post(refund_htlc))
        .route("/api/mining-tickets", post(submit_ticket))
        .route("/api/hash-mining", post(set_heartbeat_mining))
        .route("/api/ledger-mining", post(set_ledger_mining))
        .route("/api/peers", post(change_peer))
        .route("/api/settings/p2p", post(set_p2p_settings))
        .route("/api/pool", post(set_pool_settings))
        .route("/api/pool/release", post(release_pool_payouts))
        .route("/api/hash-mining/heartbeat", post(mine_heartbeat))
        .route_layer(DefaultBodyLimit::max(4 * 1024))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_operator_auth,
        ));
    Router::new()
        .route("/", get(index))
        .route("/assets/iuna-ui.js", get(iuna_ui_javascript))
        .route("/assets/alpine.min.js", get(alpine_javascript))
        .route("/api/status", get(status))
        .route("/api/heartbeats", get(heartbeats))
        .route("/api/metrics", get(metrics))
        .route("/api/blocks/{block_hash}", get(block_detail))
        .route("/api/rewards/{block_hash}", get(block_rewards))
        .route("/api/mempool", get(mempool))
        .route("/api/mempool/{id}", get(mempool_item))
        .route("/api/peers", get(peers))
        .route("/api/pool", get(pool_status))
        .route("/api/wallet/activity", get(wallet_activity))
        .route("/api/wallet/utxos", get(wallet_utxos))
        .route("/api/wallet/mining-summary", get(wallet_mining_summary))
        .route("/api/peer-targets", get(peer_targets))
        .route("/api/mining-ticket-quote", get(mining_ticket_quote))
        .route(
            "/api/htlc/{transaction_id}/{output_index}",
            get(htlc_status),
        )
        .merge(management)
        .with_state(state)
}

/// Deliberately narrow router served only when the operator opts into a separate public listener.
pub fn public_wallet_router(state: ConsensusHttpState) -> Router {
    Router::new()
        .route("/api/public/wallet/{address}", get(public_wallet_view))
        .route(
            "/api/public/rewards/{block_hash}",
            get(public_block_rewards),
        )
        .route(
            "/api/public/wallet-addresses",
            post(public_wallet_addresses).options(public_wallet_preflight),
        )
        .route(
            "/api/public/wallet-activity",
            post(public_wallet_activity).options(public_wallet_preflight),
        )
        .route(
            "/api/public/transactions",
            post(submit_signed_transaction).options(public_wallet_preflight),
        )
        .route_layer(DefaultBodyLimit::max(MAX_PUBLIC_TRANSACTION_JSON_BYTES))
        .route_layer(middleware::from_fn(public_wallet_cors))
        .merge(
            Router::new()
                .route("/api/public/stats", get(public_stats))
                .route_layer(middleware::from_fn(public_read_cors)),
        )
        .with_state(state)
}

/// Public statistics hold only chain data and take no credentials, so any site may read them.
async fn public_read_cors(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    response
}

async fn public_stats(
    State(state): State<ConsensusHttpState>,
    Query(query): Query<PublicStatsQuery>,
) -> ApiResult<PublicStatsView> {
    let internal =
        |error: anyhow::Error| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}"));
    let store = state.ui_store.clone();
    let heartbeats = query.window.heartbeats();
    let mining = tokio::task::spawn_blocking(move || {
        store.leaderboards(heartbeats, PUBLIC_STATS_RANKING_LIMIT)
    })
    .await
    .map_err(|error| internal(error.into()))?
    .map_err(internal)?;

    let mut node = state.node.lock().await;
    let (holders, top) = node.top_balances();
    let balances = top
        .iter()
        .take(PUBLIC_STATS_RANKING_LIMIT)
        .map(|entry| PublicBalanceRank {
            address: hex(&entry.address),
            amount: entry.amount,
            outputs: entry.outputs,
        })
        .collect();
    let tip = node.chain().tip();
    let mut by_key: BTreeMap<PublicKey, PublicTicketRank> = BTreeMap::new();
    let (mut active_tickets, mut active_ticket_weight, mut locked_budget) = (0, 0_u64, 0_u64);
    for ticket in tip.tickets.values() {
        let processed = tip
            .height
            .checked_sub(ticket.included_height)
            .and_then(|offset| offset.checked_add(1))
            .ok_or_else(|| internal(anyhow::anyhow!("ticket included above the tip")))?;
        let locked = ticket
            .remaining_after(processed)
            .map_err(|error| internal(error.into()))?;
        let weight = ticket.weight_at(tip.height);
        let rank = by_key.entry(ticket.mining_public_key).or_default();
        rank.tickets += 1;
        rank.locked = rank.locked.saturating_add(locked);
        locked_budget = locked_budget.saturating_add(locked);
        if let Some(weight) = weight {
            rank.active_tickets += 1;
            rank.weight = rank.weight.saturating_add(weight);
            active_tickets += 1;
            active_ticket_weight = active_ticket_weight.saturating_add(weight);
        }
    }
    let mut tickets: Vec<PublicTicketRank> = by_key
        .into_iter()
        .map(|(key, rank)| PublicTicketRank {
            address: hex(&address_from_public_key(&key)),
            ..rank
        })
        .collect();
    tickets.sort_by(|left, right| {
        (right.weight, right.locked)
            .cmp(&(left.weight, left.locked))
            .then_with(|| left.address.cmp(&right.address))
    });
    tickets.truncate(PUBLIC_STATS_RANKING_LIMIT);
    Ok(Json(PublicStatsView {
        network: chain_params().id,
        network_name: chain_params().name,
        app_version: env!("CARGO_PKG_VERSION"),
        heartbeat_height: tip.height,
        tip_hash: hex(&tip.tip),
        tip_timestamp: tip.tip_timestamp,
        ledger_blocks: tip.ledger_blocks,
        minted: tip.minted,
        utxos: tip.utxos.len(),
        holders,
        tracked_tickets: tip.tickets.len(),
        active_tickets,
        active_ticket_weight,
        locked_budget,
        window: query.window,
        mining,
        balances,
        tickets,
    }))
}

async fn public_wallet_view(
    State(state): State<ConsensusHttpState>,
    Path(address): Path<String>,
    Query(query): Query<PublicWalletQuery>,
) -> ApiResult<PublicWalletView> {
    let address = decode_hex_32(&address, "address")
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, error.to_string()))?;
    let mut node = state.node.lock().await;
    let owned = node.owned_outputs(&address);
    let used = node.address_used(&address);
    let chain = node.chain().tip();
    let mut balance = 0_u64;
    let mut spendable_balance = 0_u64;
    let mut utxos = Vec::new();
    let page_start = query.utxo_offset.min(owned.len());
    let page_end = page_start
        .saturating_add(MAX_PUBLIC_WALLET_UTXOS)
        .min(owned.len());
    let utxos_truncated = page_end < owned.len();
    for (index, (point, output)) in owned.iter().enumerate() {
        balance = balance.checked_add(output.value).ok_or_else(|| {
            api_error(StatusCode::INTERNAL_SERVER_ERROR, "wallet balance overflow")
        })?;
        let is_reserved = node.is_input_reserved(point);
        if !is_reserved {
            spendable_balance = spendable_balance.checked_add(output.value).ok_or_else(|| {
                api_error(StatusCode::INTERNAL_SERVER_ERROR, "wallet balance overflow")
            })?;
        }
        if index < page_start || index >= page_end {
            continue;
        }
        utxos.push(PublicWalletUtxo {
            transaction_id: hex(&point.transaction_id),
            output_index: point.output_index,
            value: output.value,
            reserved: is_reserved,
        });
    }
    let pending_transaction_ids = node
        .pending_transactions()
        .iter()
        .filter(|transaction| {
            transaction
                .inputs
                .iter()
                .any(|input| input.owner() == address)
        })
        .map(|transaction| hex(&transaction.id()))
        .collect();
    Ok(Json(PublicWalletView {
        network: chain_params().id,
        network_name: chain_params().name,
        heartbeat_height: chain.height,
        tip_timestamp: chain.tip_timestamp,
        tip_hash: hex(&chain.tip),
        ledger_blocks: chain.ledger_blocks,
        address: hex(&address),
        used,
        balance,
        spendable_balance,
        utxos,
        pending_transaction_ids,
        utxos_truncated,
        next_utxo_offset: utxos_truncated.then_some(page_end),
    }))
}

/// Summaries for a batch of addresses at one Heartbeat tip, so wallet discovery costs one
/// request per gap window instead of one per address.
async fn public_wallet_addresses(
    State(state): State<ConsensusHttpState>,
    Json(request): Json<PublicWalletAddressesRequest>,
) -> ApiResult<PublicWalletAddressesView> {
    if request.addresses.is_empty() || request.addresses.len() > MAX_PUBLIC_WALLET_ADDRESSES {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            format!("request between 1 and {MAX_PUBLIC_WALLET_ADDRESSES} addresses"),
        ));
    }
    let addresses = request
        .addresses
        .iter()
        .map(|address| decode_hex_32(address, "address"))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, error.to_string()))?;
    let overflow = || api_error(StatusCode::INTERNAL_SERVER_ERROR, "wallet balance overflow");
    let mut node = state.node.lock().await;
    let mut summaries = Vec::with_capacity(addresses.len());
    for address in &addresses {
        let owned = node.owned_outputs(address);
        let mut balance = 0_u64;
        let mut spendable_balance = 0_u64;
        for (point, output) in &owned {
            balance = balance.checked_add(output.value).ok_or_else(overflow)?;
            if !node.is_input_reserved(point) {
                spendable_balance = spendable_balance
                    .checked_add(output.value)
                    .ok_or_else(overflow)?;
            }
        }
        summaries.push(PublicWalletAddressSummary {
            address: hex(address),
            used: node.address_used(address),
            balance,
            spendable_balance,
            utxo_count: owned.len(),
        });
    }
    let requested = addresses.iter().copied().collect::<BTreeSet<_>>();
    let pending_transaction_ids = node
        .pending_transactions()
        .iter()
        .filter(|transaction| {
            transaction
                .inputs
                .iter()
                .any(|input| requested.contains(&input.owner()))
        })
        .map(|transaction| hex(&transaction.id()))
        .collect();
    let chain = node.chain().tip();
    Ok(Json(PublicWalletAddressesView {
        network: chain_params().id,
        network_name: chain_params().name,
        heartbeat_height: chain.height,
        tip_timestamp: chain.tip_timestamp,
        tip_hash: hex(&chain.tip),
        ledger_blocks: chain.ledger_blocks,
        addresses: summaries,
        pending_transaction_ids,
    }))
}

/// Activity for a deterministic browser wallet. The caller submits the public identity and
/// addresses it discovered through the bounded summary endpoint; private keys never leave it.
async fn public_wallet_activity(
    State(state): State<ConsensusHttpState>,
    Json(request): Json<PublicWalletActivityRequest>,
) -> ApiResult<PublicWalletActivityView> {
    if request.addresses.is_empty()
        || request.addresses.len() > MAX_PUBLIC_WALLET_ACTIVITY_ADDRESSES
    {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            format!("request between 1 and {MAX_PUBLIC_WALLET_ACTIVITY_ADDRESSES} addresses"),
        ));
    }
    let owners = request
        .addresses
        .iter()
        .map(|address| decode_hex_32(address, "address"))
        .collect::<Result<BTreeSet<_>, _>>()
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, error.to_string()))?;
    let public_key = decode_hex_32(&request.public_key, "public key")
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, error.to_string()))?;
    if !owners.contains(&address_from_public_key(&public_key)) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "public key does not belong to the requested wallet addresses",
        ));
    }
    let (rewards, projected_inputs) = projected_wallet_page(
        state.ui_store.clone(),
        hex(&public_key),
        owners.clone(),
        request.before_height,
    )
    .await?;
    let node = state.node.lock().await;
    let chain = node.chain();
    let empty_block_outputs = std::collections::BTreeMap::new();
    let pending = node
        .pending_transactions()
        .iter()
        .filter_map(|transaction| {
            transaction_activity(
                &owners,
                transaction,
                Some(chain.tip()),
                &empty_block_outputs,
                None,
                None,
            )
        })
        .chain(
            node.pending_tickets()
                .iter()
                .filter_map(|ticket| ticket_activity(&owners, ticket, None, None)),
        )
        .collect();
    let (scanned_heartbeats, confirmed, next_before_height) = confirmed_wallet_activity(
        chain,
        &owners,
        &rewards,
        &projected_inputs,
        activity_start(
            &node.canonical_hashes(),
            chain.tip().tip,
            request.before_height,
        ),
        WALLET_ACTIVITY_PAGE_HEARTBEATS,
    );
    let tip = chain.tip();
    Ok(Json(PublicWalletActivityView {
        heartbeat_height: tip.height,
        tip_timestamp: tip.tip_timestamp,
        tip_hash: hex(&tip.tip),
        scanned_heartbeats,
        pending,
        confirmed,
        next_before_height,
    }))
}

fn transaction_activity(
    owners: &BTreeSet<Address>,
    transaction: &Transaction,
    state: Option<&ConsensusState>,
    block_outputs: &std::collections::BTreeMap<OutPoint, u64>,
    height: Option<u64>,
    timestamp: Option<u64>,
) -> Option<WalletActivityItem> {
    let owned_inputs = transaction
        .inputs
        .iter()
        .filter(|input| owners.contains(&input.owner()))
        .try_fold(0_u64, |total, input| {
            let value = block_outputs
                .get(&input.previous_output)
                .copied()
                .or_else(|| {
                    state?
                        .utxos
                        .get(&input.previous_output)
                        .map(|output| output.value)
                })?;
            total.checked_add(value)
        })?;
    let owned_outputs = transaction
        .outputs
        .iter()
        .filter(|output| owners.contains(&output.owner))
        .try_fold(0_u64, |total, output| total.checked_add(output.value))?;
    if owned_inputs == 0 && owned_outputs == 0 {
        return None;
    }
    let delta = i128::from(owned_outputs) - i128::from(owned_inputs);
    let (kind, amount, counterparty) = match delta.cmp(&0) {
        std::cmp::Ordering::Less => (
            "sent",
            u64::try_from(-delta).ok()?,
            transaction
                .outputs
                .iter()
                .find(|output| !owners.contains(&output.owner))
                .map(|output| hex(&output.owner)),
        ),
        std::cmp::Ordering::Greater => (
            "received",
            u64::try_from(delta).ok()?,
            transaction
                .inputs
                .iter()
                .find(|input| !owners.contains(&input.owner()))
                .map(|input| hex(&input.owner())),
        ),
        std::cmp::Ordering::Equal => ("self", 0, None),
    };
    Some(WalletActivityItem {
        kind,
        id: hex(&transaction.id()),
        heartbeat_height: height,
        timestamp,
        amount,
        counterparty,
    })
}

/// Input values keyed by the block that spent them, as the projection resolved them when the
/// block was applied.
type ProjectedInputValues = BTreeMap<String, BTreeMap<OutPoint, u64>>;

/// The projected rewards and input values of one wallet page. They are read before the node lock,
/// so SQLite never holds up the node. The newest page is refetched on every refresh, so it degrades
/// to chain data alone rather than take the wallet's outputs down with it. An older page is
/// fetched once, since the client moves its cursor past it, so there a failed read is an error.
async fn projected_wallet_page(
    store: ConsensusUiStore,
    rewards_owner: String,
    owners: BTreeSet<Address>,
    before_height: Option<u64>,
) -> std::result::Result<
    (BTreeMap<String, WalletRewards>, ProjectedInputValues),
    (StatusCode, Json<ApiError>),
> {
    // SQLite integers are signed; every height lies below this bound anyway.
    let before_height = before_height.map(|height| height.min(i64::MAX as u64));
    let page = tokio::task::spawn_blocking(move || {
        let rewards = store.wallet_rewards_before(
            &rewards_owner,
            before_height,
            WALLET_ACTIVITY_PAGE_HEARTBEATS,
        )?;
        let details = store.block_details_before(before_height, WALLET_ACTIVITY_PAGE_HEARTBEATS)?;
        let mut rewards = rewards;
        add_split_rewards(&mut rewards, &details, &owners);
        anyhow::Ok((rewards, projected_input_values(&details)))
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|page| page);
    page.or_else(|error| {
        eprintln!("reading projected wallet page failed: {error:#}");
        if before_height.is_none() {
            return Ok(Default::default());
        }
        Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "wallet history is temporarily unavailable",
        ))
    })
}

/// Adds what reward splits paid `owners` to the Heartbeat rewards of their blocks, as a pool pays
/// its miners. The projection keys rewards by miner key, which only gets what a split leaves.
fn add_split_rewards(
    rewards: &mut BTreeMap<String, WalletRewards>,
    details: &[String],
    owners: &BTreeSet<Address>,
) {
    for detail in details
        .iter()
        .filter_map(|detail| serde_json::from_str::<BlockDetailView>(detail).ok())
    {
        let total = detail.rewards.heartbeat.total;
        let paid = detail
            .reward_split
            .iter()
            .filter(|share| {
                decode_hex_32(&share.address, "address")
                    .is_ok_and(|address| owners.contains(&address))
            })
            .map(|share| {
                u64::try_from(
                    u128::from(total) * u128::from(share.basis_points)
                        / u128::from(REWARD_SHARE_DENOMINATOR),
                )
                .unwrap_or(0)
            })
            .fold(0_u64, u64::saturating_add);
        if paid > 0 {
            let reward = rewards.entry(detail.block_hash).or_default();
            reward.heartbeat = reward.heartbeat.saturating_add(paid);
        }
    }
}

fn projected_input_values(details: &[String]) -> ProjectedInputValues {
    details
        .iter()
        .filter_map(|detail| serde_json::from_str::<BlockDetailView>(detail).ok())
        .map(|detail| {
            let transaction_inputs = detail
                .ledger
                .iter()
                .flat_map(|ledger| ledger.transactions.iter())
                .flat_map(|transaction| transaction.inputs.iter());
            let ticket_inputs = detail
                .tickets
                .iter()
                .flat_map(|ticket| ticket.inputs.iter());
            let values = transaction_inputs
                .chain(ticket_inputs)
                .filter_map(|input| {
                    Some((
                        OutPoint {
                            transaction_id: decode_hex_32(&input.transaction_id, "input").ok()?,
                            output_index: input.output_index,
                        },
                        input.value?,
                    ))
                })
                .collect();
            (detail.block_hash, values)
        })
        .collect()
}

/// One chronological wallet-activity page, newest first. Remote clients can page to any height,
/// so this never replays a block: input values come from a state still at hand, or else from the
/// projection. Without either, a spend from the page is left out rather than priced wrongly.
/// The newest canonical block of a page that ends before `before_height`, looked up by height
/// so a page deep in history does not walk back from the tip under the node lock. `None` when
/// nothing lies below it.
fn activity_start(canonical: &[Hash], tip: Hash, before_height: Option<u64>) -> Option<Hash> {
    let Some(before) = before_height else {
        return Some(tip);
    };
    let height = usize::try_from(before.checked_sub(1)?).ok()?;
    match canonical.get(height) {
        Some(hash) => Some(*hash),
        // A cursor above the tip, from a client that saw a longer chain, starts at the tip.
        None if height >= canonical.len() => Some(tip),
        None => None,
    }
}

fn confirmed_wallet_activity(
    chain: &Chain,
    owners: &BTreeSet<Address>,
    rewards: &BTreeMap<String, WalletRewards>,
    projected_inputs: &ProjectedInputValues,
    start: Option<Hash>,
    page_heartbeats: u64,
) -> (u64, Vec<WalletActivityItem>, Option<u64>) {
    let mut blocks = Vec::new();
    let mut cursor = start;
    while let Some(hash) = cursor {
        let Some(block) = chain.block(&hash) else {
            break;
        };
        cursor = block.header.parent;
        blocks.push(block);
        if blocks.len() >= usize::try_from(page_heartbeats).unwrap_or(usize::MAX) {
            break;
        }
    }
    let scanned = u64::try_from(blocks.len()).unwrap_or(u64::MAX);
    let Some(oldest) = blocks.last() else {
        return (scanned, Vec::new(), None);
    };
    let next_before_height = oldest.header.parent.map(|_| oldest.header.height);
    let mut confirmed = Vec::new();
    for block in blocks {
        let block_hash = hex(&block.hash());
        let mut items = Vec::new();
        if let Some(reward) = rewards.get(&block_hash) {
            if reward.heartbeat > 0 {
                items.push(WalletActivityItem {
                    kind: "heartbeat_reward",
                    id: block_hash.clone(),
                    heartbeat_height: Some(block.header.height),
                    timestamp: Some(block.header.timestamp),
                    amount: reward.heartbeat,
                    counterparty: None,
                });
            }
            if reward.ledger > 0 {
                items.push(WalletActivityItem {
                    kind: "ledger_reward",
                    id: block_hash.clone(),
                    heartbeat_height: Some(block.header.height),
                    timestamp: Some(block.header.timestamp),
                    amount: reward.ledger,
                    counterparty: None,
                });
            }
        }
        let parent_state = block
            .header
            .parent
            .and_then(|parent| chain.kept_state(&parent));
        let mut block_outputs = projected_inputs
            .get(&block_hash)
            .cloned()
            .unwrap_or_default();
        for transaction in block
            .sidecar
            .iter()
            .flat_map(|sidecar| sidecar.transactions.iter())
        {
            if let Some(item) = transaction_activity(
                owners,
                transaction,
                parent_state,
                &block_outputs,
                Some(block.header.height),
                Some(block.header.timestamp),
            ) {
                items.push(item);
            }
            let transaction_id = transaction.id();
            block_outputs.extend(
                transaction
                    .outputs
                    .iter()
                    .enumerate()
                    .map(|(index, output)| {
                        (
                            OutPoint {
                                transaction_id,
                                output_index: u32::try_from(index).unwrap_or(u32::MAX),
                            },
                            output.value,
                        )
                    }),
            );
        }
        items.extend(block.tickets.iter().filter_map(|ticket| {
            ticket_activity(
                owners,
                ticket,
                Some(block.header.height),
                Some(block.header.timestamp),
            )
        }));
        confirmed.extend(items);
    }
    (scanned, confirmed, next_before_height)
}

fn ticket_activity(
    owners: &BTreeSet<Address>,
    ticket: &crate::consensus::TicketTransaction,
    height: Option<u64>,
    timestamp: Option<u64>,
) -> Option<WalletActivityItem> {
    ticket
        .inputs
        .iter()
        .any(|input| owners.contains(&address_from_public_key(&input.public_key)))
        .then(|| WalletActivityItem {
            kind: "ticket",
            id: hex(&ticket.id()),
            heartbeat_height: height,
            timestamp,
            amount: ticket.budget,
            counterparty: None,
        })
}

/// The node wallet's UTXOs, mempool entries and recent confirmed activity, newest first.
async fn wallet_activity(
    State(state): State<ConsensusHttpState>,
    Query(query): Query<WalletActivityQuery>,
) -> ApiResult<WalletActivityView> {
    // A locked wallet's history stays private, like its balance in the status.
    let wallet = unlocked_wallet(&state)?;
    let public_key = wallet.public_key();
    let owners = wallet.owned_addresses();
    let (rewards, projected_inputs) = projected_wallet_page(
        state.ui_store.clone(),
        hex(&public_key),
        owners.clone(),
        query.before_height,
    )
    .await?;
    let node = state.node.lock().await;
    let chain = node.chain();
    let empty_block_outputs = std::collections::BTreeMap::new();
    let mut pending = node
        .pending_transactions()
        .iter()
        .filter_map(|transaction| {
            transaction_activity(
                &owners,
                transaction,
                Some(chain.tip()),
                &empty_block_outputs,
                None,
                None,
            )
        })
        .collect::<Vec<_>>();
    pending.extend(
        node.pending_tickets()
            .iter()
            .filter_map(|ticket| ticket_activity(&owners, ticket, None, None)),
    );
    let (scanned, confirmed, next_before_height) = confirmed_wallet_activity(
        chain,
        &owners,
        &rewards,
        &projected_inputs,
        activity_start(
            &node.canonical_hashes(),
            chain.tip().tip,
            query.before_height,
        ),
        WALLET_ACTIVITY_PAGE_HEARTBEATS,
    );
    Ok(Json(WalletActivityView {
        public_key: hex(&public_key),
        tip_hash: hex(&chain.tip().tip),
        scanned_heartbeats: scanned,
        pending,
        confirmed,
        next_before_height,
    }))
}

/// What the node wallet earned by mining and spent on tickets over a window, from the projection.
async fn wallet_mining_summary(
    State(state): State<ConsensusHttpState>,
    Query(query): Query<WalletMiningSummaryQuery>,
) -> ApiResult<WalletMiningSummaryView> {
    let public_key = hex(&unlocked_wallet(&state)?.public_key());
    let store = state.ui_store.clone();
    let heartbeats = query.window.heartbeats();
    let key = public_key.clone();
    let summary = tokio::task::spawn_blocking(move || store.mining_summary(&key, heartbeats))
        .await
        .map_err(anyhow::Error::from)
        .and_then(|summary| summary)
        .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;
    Ok(Json(WalletMiningSummaryView {
        public_key,
        window: query.window,
        summary,
    }))
}

/// The node wallet's unspent outputs, a page at a time. Separate from the activity, which the UI
/// polls, because a long-running miner can hold thousands of outputs.
async fn wallet_utxos(
    State(state): State<ConsensusHttpState>,
    Query(query): Query<WalletUtxosQuery>,
) -> ApiResult<WalletUtxosView> {
    let wallet = unlocked_wallet(&state)?;
    let owners = wallet.owned_addresses();
    let mut node = state.node.lock().await;
    let mut owned = owners
        .iter()
        .flat_map(|owner| node.owned_outputs(owner))
        .collect::<Vec<_>>();
    owned.sort_unstable_by(|(left_point, left), (right_point, right)| {
        right
            .value
            .cmp(&left.value)
            .then_with(|| left_point.cmp(right_point))
    });
    let start = query.offset.min(owned.len());
    let end = start
        .saturating_add(query.limit.clamp(1, MAX_PUBLIC_WALLET_UTXOS))
        .min(owned.len());
    let utxos = owned[start..end]
        .iter()
        .map(|(point, output)| PublicWalletUtxo {
            transaction_id: hex(&point.transaction_id),
            output_index: point.output_index,
            value: output.value,
            reserved: node.is_input_reserved(point),
        })
        .collect();
    Ok(Json(WalletUtxosView {
        public_key: hex(&wallet.public_key()),
        tip_hash: hex(&node.chain().tip().tip),
        total: owned.len(),
        utxos,
        next_offset: (end < owned.len()).then_some(end),
    }))
}

/// Every address in the node wallet's bounded recovery window. This is an authenticated
/// management view because the complete address set reveals more wallet history than status.
async fn wallet_addresses(
    State(state): State<ConsensusHttpState>,
) -> std::result::Result<Response, ApiErrorResponse> {
    let wallet = unlocked_wallet(&state)?;
    // Deriving the complete recovery window is CPU work and does not need the consensus lock.
    let receive_addresses = (0..WALLET_ADDRESS_SCAN_LIMIT)
        .map(|index| wallet.receive_address(index))
        .collect::<Vec<_>>();
    let change_addresses = (0..WALLET_ADDRESS_SCAN_LIMIT)
        .map(|index| wallet.change_address(index))
        .collect::<Vec<_>>();
    let mut node = state.node.lock().await;
    let current_receive_index = receive_addresses
        .iter()
        .position(|address| !node.address_used(address));
    let mut addresses = Vec::with_capacity(1 + 2 * WALLET_ADDRESS_SCAN_LIMIT as usize);
    let mining_address = wallet.address();
    addresses.push(WalletAddressView {
        kind: "mining",
        index: None,
        address: hex(&mining_address),
        used: node.address_used(&mining_address),
        current: false,
    });
    for (index, address) in receive_addresses.into_iter().enumerate() {
        addresses.push(WalletAddressView {
            kind: "receive",
            index: Some(u32::try_from(index).expect("wallet address index fits u32")),
            address: hex(&address),
            used: node.address_used(&address),
            current: current_receive_index == Some(index),
        });
    }
    for (index, address) in change_addresses.into_iter().enumerate() {
        addresses.push(WalletAddressView {
            kind: "change",
            index: Some(u32::try_from(index).expect("wallet address index fits u32")),
            address: hex(&address),
            used: node.address_used(&address),
            current: false,
        });
    }
    let mut response = Json(WalletAddressesView { addresses }).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn block_detail(
    State(state): State<ConsensusHttpState>,
    Path(block_hash): Path<String>,
) -> std::result::Result<Response, ApiErrorResponse> {
    let block_hash = decode_hex_32(&block_hash, "block hash")
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, error.to_string()))?;
    // An old block's parent state can be a long replay away, which must not happen under the node
    // lock on a public route. Blocks that are not projected use a state at hand or none: the
    // modal then shows what the block itself holds, without input values and fees.
    let store = state.ui_store.clone();
    let projected_hash = hex(&block_hash);
    let projected = tokio::task::spawn_blocking(move || store.block_detail(&projected_hash))
        .await
        .map_err(anyhow::Error::from)
        .and_then(|detail| detail)
        .unwrap_or_else(|error| {
            eprintln!("reading block detail failed: {error:#}");
            None
        });
    if let Some(detail) = projected {
        return Ok((
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            detail,
        )
            .into_response());
    }
    let node = state.node.lock().await;
    let chain = node.chain();
    let block = chain
        .block(&block_hash)
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "unknown Heartbeat block"))?;
    let parent_state = block
        .header
        .parent
        .and_then(|parent| chain.kept_state(&parent));
    let detail = block_detail_view(block, parent_state)
        .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    Ok(Json(detail).into_response())
}

/// The operator's view: a block that is not projected yet is built from state at hand.
async fn block_rewards(
    State(state): State<ConsensusHttpState>,
    Path(block_hash): Path<String>,
) -> ApiResult<BlockRewardBreakdownView> {
    let block_hash = decode_hex_32(&block_hash, "block hash")
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, error.to_string()))?;
    if let Some(rewards) = projected_rewards(&state, &block_hash).await? {
        return Ok(Json(rewards));
    }
    let node = state.node.lock().await;
    let chain = node.chain();
    let block = chain
        .block(&block_hash)
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "unknown Heartbeat block"))?;
    let parent_state = block
        .header
        .parent
        .and_then(|parent| chain.kept_state(&parent));
    let detail = block_detail_view(block, parent_state)
        .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    reward_breakdown(
        &detail,
        block.header.parent,
        block.header.miner_public_key,
        ledger_winner_public_key(block, parent_state)
            .map(|key| hex(&address_from_public_key(&key))),
    )
    .map(Json)
    .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))
}

/// The public listener reads only the projection, so a remote client never takes the node lock
/// or replays a block. Wallet activity comes from the same projection, so its rewards are there.
async fn public_block_rewards(
    State(state): State<ConsensusHttpState>,
    Path(block_hash): Path<String>,
) -> ApiResult<BlockRewardBreakdownView> {
    let block_hash = decode_hex_32(&block_hash, "block hash")
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, error.to_string()))?;
    projected_rewards(&state, &block_hash)
        .await?
        .map(Json)
        .ok_or_else(|| {
            api_error(
                StatusCode::NOT_FOUND,
                "unknown or not yet indexed Heartbeat",
            )
        })
}

async fn projected_rewards(
    state: &ConsensusHttpState,
    block_hash: &[u8; 32],
) -> std::result::Result<Option<BlockRewardBreakdownView>, ApiErrorResponse> {
    let store = state.ui_store.clone();
    let projected_hash = hex(block_hash);
    let projected = tokio::task::spawn_blocking(move || store.projected_block(&projected_hash))
        .await
        .map_err(anyhow::Error::from)
        .and_then(|projected| projected)
        .unwrap_or_else(|error| {
            eprintln!("reading projected block failed: {error:#}");
            None
        });
    let Some((summary, detail)) = projected else {
        return Ok(None);
    };
    let internal =
        |error: anyhow::Error| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}"));
    let detail: BlockDetailView =
        serde_json::from_str(&detail).map_err(|error| internal(error.into()))?;
    let parent = summary
        .parent_hash
        .as_deref()
        .map(|parent| decode_hex_32(parent, "parent hash"))
        .transpose()
        .map_err(internal)?;
    let miner = decode_hex_32(&summary.miner_public_key, "miner public key").map_err(internal)?;
    reward_breakdown(&detail, parent, miner, summary.ledger_miner_address)
        .map(Some)
        .map_err(internal)
}

/// The mining key of the ticket that won a carried Ledger block, known from the parent state.
pub fn ledger_winner_public_key(
    block: &HeartbeatBlock,
    parent: Option<&ConsensusState>,
) -> Option<PublicKey> {
    let sidecar = block.sidecar.as_ref()?;
    parent?
        .tickets
        .get(&sidecar.header.ticket_id)
        .map(|ticket| ticket.mining_public_key)
}

/// `parent` and `miner` are what the reward output IDs commit to besides the detail itself.
pub fn reward_breakdown(
    detail: &BlockDetailView,
    parent: Option<Hash>,
    miner: PublicKey,
    finalizer_address: Option<String>,
) -> Result<BlockRewardBreakdownView> {
    let miner_address = Some(hex(&address_from_public_key(&miner)));
    let transactions = detail
        .ledger
        .as_ref()
        .map_or(&[][..], |ledger| &ledger.transactions);
    let fee_shares = |share: fn(&FeeSplitView) -> &FeeShareView| {
        transactions.iter().map(move |transaction| {
            let value = transaction
                .fee_split
                .as_ref()
                .map_or(0, |split| share(split).value);
            (transaction.id.as_str(), value)
        })
    };
    let heartbeat = &detail.rewards.heartbeat;
    let heartbeat_inputs = [
        itemised_inputs(
            "ledger_fee_share",
            fee_shares(|split| &split.heartbeat_miner),
            heartbeat.ledger_transaction_fees,
        ),
        itemised_inputs(
            "inclusion_fee",
            detail
                .tickets
                .iter()
                .map(|ticket| (ticket.id.as_str(), ticket.fee.unwrap_or(0))),
            heartbeat.ticket_inclusion_fees,
        ),
        itemised_inputs("expenditure", std::iter::empty(), heartbeat.expenditure),
    ]
    .concat();
    let ledger_rewards = detail.rewards.ledger.as_ref();
    let payouts = PayoutBreakdown {
        subsidy: ledger_rewards.map_or(0, |ledger| ledger.subsidy),
        winner_fees: ledger_rewards.map_or(0, |ledger| ledger.ledger_transaction_fees),
        heartbeat_fees: heartbeat.ledger_transaction_fees,
        inclusion_fees: heartbeat.ticket_inclusion_fees,
        expenditure: heartbeat.expenditure,
    };
    let candidate = detail
        .ledger
        .as_ref()
        .map(|ledger| decode_hex_32(&ledger.candidate_hash, "candidate hash"))
        .transpose()?;
    let output = |source, transaction_id: Hash, output_index, owner: &Option<String>, value| {
        RewardOutputView {
            source,
            transaction_id: hex(&transaction_id),
            output_index,
            owner: owner.clone(),
            value,
        }
    };
    let reward_split = detail
        .reward_split
        .iter()
        .map(|share| {
            Ok(RewardShare {
                address: decode_hex_32(&share.address, "reward share address")?,
                basis_points: share.basis_points,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    // Reward IDs commit to the parent. Without one (genesis) there are no reward amounts either.
    let heartbeat_outputs = match parent {
        Some(parent) if heartbeat.total > 0 => {
            let id = heartbeat_payout_id(
                parent,
                detail.height,
                miner,
                &reward_split,
                candidate,
                &payouts,
            );
            heartbeat_payout_outputs(&miner, &reward_split, heartbeat.total)?
                .into_iter()
                .map(|(index, paid)| {
                    output(
                        "heartbeat_payout",
                        id,
                        index,
                        &Some(hex(&paid.owner)),
                        paid.value,
                    )
                })
                .collect()
        }
        _ => Vec::new(),
    };
    let ledger_outputs = match (parent, candidate, detail.ledger.as_ref()) {
        (Some(parent), Some(candidate), Some(ledger)) => {
            let settlement = ledger_settlement_id(
                parent,
                detail.height,
                candidate,
                decode_hex_32(&ledger.winning_ticket_id, "winning ticket")?,
                miner,
                &payouts,
            );
            [
                (0, "subsidy", payouts.subsidy),
                (1, "ledger_fee_share", payouts.winner_fees),
            ]
            .into_iter()
            .filter(|(_, _, value)| *value > 0)
            .map(|(index, source, value)| {
                output(source, settlement, index, &finalizer_address, value)
            })
            .collect()
        }
        _ => Vec::new(),
    };
    Ok(BlockRewardBreakdownView {
        block_hash: detail.block_hash.clone(),
        height: detail.height,
        heartbeat: RewardBreakdownView {
            total: heartbeat.total,
            owner: miner_address,
            inputs: heartbeat_inputs,
            outputs: heartbeat_outputs,
        },
        ledger: ledger_rewards.map(|ledger| RewardBreakdownView {
            total: ledger.total,
            owner: finalizer_address.clone(),
            outputs: ledger_outputs,
            inputs: [
                itemised_inputs("subsidy", std::iter::empty(), ledger.subsidy),
                itemised_inputs(
                    "ledger_fee_share",
                    fee_shares(|split| &split.ledger_winner),
                    ledger.ledger_transaction_fees,
                ),
            ]
            .concat(),
        }),
    })
}

/// Lists each paying item when the items add up to the committed `total`, and otherwise (for
/// instance without the parent state that prices them) one block-wide input.
fn itemised_inputs<'a>(
    source: &'static str,
    items: impl Iterator<Item = (&'a str, u64)>,
    total: u64,
) -> Vec<RewardInputView> {
    let listed: Vec<_> = items.filter(|(_, value)| *value > 0).collect();
    let sum = listed
        .iter()
        .try_fold(0_u64, |sum, (_, value)| sum.checked_add(*value));
    if !listed.is_empty() && sum == Some(total) {
        return listed
            .into_iter()
            .map(|(id, value)| RewardInputView {
                source,
                id: Some(id.to_owned()),
                value,
            })
            .collect();
    }
    if total == 0 {
        return Vec::new();
    }
    vec![RewardInputView {
        source,
        id: None,
        value: total,
    }]
}

pub fn block_detail_view(
    block: &HeartbeatBlock,
    parent_state: Option<&ConsensusState>,
) -> std::result::Result<BlockDetailView, ConsensusError> {
    let payouts = parent_state
        .map(|parent| block_payouts(parent, block))
        .transpose()?
        .unwrap_or_default();
    let heartbeat_total = payouts.heartbeat_total()?;
    let ledger_total = payouts
        .subsidy
        .checked_add(payouts.winner_fees)
        .ok_or(ConsensusError::Arithmetic)?;
    let rewards = BlockRewardsView {
        heartbeat: HeartbeatRewardView {
            total: heartbeat_total,
            ledger_transaction_fees: payouts.heartbeat_fees,
            ticket_inclusion_fees: payouts.inclusion_fees,
            expenditure: payouts.expenditure,
        },
        ledger: block.sidecar.as_ref().map(|_| LedgerRewardView {
            total: ledger_total,
            subsidy: payouts.subsidy,
            ledger_transaction_fees: payouts.winner_fees,
        }),
    };
    let ticket_state = parent_state
        .map(|parent| ticket_input_state(parent, block))
        .transpose()?;
    let tickets = block
        .tickets
        .iter()
        .map(|ticket| {
            let parts = ticket_view_parts(ticket, ticket_state.as_ref());
            TicketPurchaseView {
                id: parts.id,
                version: ticket.version,
                budget: ticket.budget,
                duration: ticket.duration,
                lifecycle_heartbeats: ticket_lifecycle_length(ticket.duration),
                fee: parts.fee,
                fee_recipient: hex(&address_from_public_key(&block.header.miner_public_key)),
                mining_public_key: parts.mining_public_key,
                lottery_seed: parts.lottery_seed,
                inputs: parts.inputs,
                change: parts.change,
            }
        })
        .collect();
    let winner = parent_state
        .map(|parent| sidecar_winner(parent, block))
        .transpose()?
        .flatten();
    let mut fees_before = 0_u64;
    let ledger = block.sidecar.as_ref().map(|sidecar| LedgerBlockView {
        candidate_hash: hex(&sidecar.header.hash()),
        candidate_signature: (!sidecar.header.signature.is_empty())
            .then(|| hex(&sidecar.header.signature)),
        deadline_fallback: sidecar.transactions.is_empty() && sidecar.header.signature.is_empty(),
        winning_ticket_id: hex(&sidecar.header.ticket_id),
        lottery_heartbeat: hex(&sidecar.header.lottery_heartbeat),
        lottery_height: sidecar.header.lottery_height,
        slot: sidecar.header.slot,
        transactions: sidecar
            .transactions
            .iter()
            .map(|transaction| {
                let mut view = transaction_view(transaction, parent_state);
                view.fee_split = view.fee.map(|fee| {
                    let split = block_fee_split(
                        fees_before,
                        fee,
                        block.header.miner_public_key,
                        winner.as_ref().map(|winner| winner.mining_public_key),
                    );
                    fees_before = fees_before.saturating_add(fee);
                    split
                });
                view
            })
            .collect(),
    });
    Ok(BlockDetailView {
        block_hash: hex(&block.hash()),
        height: block.header.height,
        rewards,
        tickets,
        ledger,
        reward_split: block
            .header
            .reward_split
            .iter()
            .map(|share| RewardShareView {
                address: hex(&share.address),
                basis_points: share.basis_points,
            })
            .collect(),
    })
}

async fn mempool(State(state): State<ConsensusHttpState>) -> ApiResult<MempoolView> {
    let node = state.node.lock().await;
    let tip = node.chain().tip();
    let (transactions, tickets) = node.mempool_preview(MEMPOOL_PREVIEW_ITEMS);
    Ok(Json(MempoolView {
        ledger_transactions: transactions
            .into_iter()
            .map(|transaction| {
                let view = transaction_view(transaction, Some(tip));
                MempoolTransactionSummary {
                    id: view.id,
                    version: view.version,
                    input_count: view.inputs.len(),
                    output_count: view.outputs.len(),
                    total_output: view.total_output,
                    fee: view.fee,
                    fee_split: view.fee_split,
                }
            })
            .collect(),
        mining_tickets: tickets
            .into_iter()
            .map(|ticket| MempoolTicketSummary {
                id: hex(&ticket.id()),
                version: ticket.version,
                budget: ticket.budget,
                duration: ticket.duration,
                lifecycle_heartbeats: ticket_lifecycle_length(ticket.duration),
                fee: ticket_fee(&tip.utxos, ticket),
                mining_public_key: hex(&ticket.mining_public_key),
            })
            .collect(),
    }))
}

async fn mempool_item(
    State(state): State<ConsensusHttpState>,
    Path(id): Path<String>,
) -> ApiResult<MempoolItemView> {
    let id = decode_hex_32(&id, "mempool item id")
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, error.to_string()))?;
    let node = state.node.lock().await;
    let tip = node.chain().tip();
    if let Some(transaction) = node.pending_transaction(&id) {
        return Ok(Json(MempoolItemView::Transaction(transaction_view(
            transaction,
            Some(tip),
        ))));
    }
    let ticket = node
        .pending_ticket(&id)
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "not in the mempool"))?;
    let parts = ticket_view_parts(ticket, Some(tip));
    Ok(Json(MempoolItemView::Ticket(MempoolTicketView {
        id: parts.id,
        version: ticket.version,
        budget: ticket.budget,
        duration: ticket.duration,
        lifecycle_heartbeats: ticket_lifecycle_length(ticket.duration),
        fee: parts.fee,
        mining_public_key: parts.mining_public_key,
        lottery_seed: parts.lottery_seed,
        inputs: parts.inputs,
        change: parts.change,
    })))
}

fn transaction_view(
    transaction: &Transaction,
    parent_state: Option<&crate::consensus::ConsensusState>,
) -> LedgerTransactionView {
    let total_output = transaction
        .outputs
        .iter()
        .fold(0_u64, |total, output| total.saturating_add(output.value));
    let total_input = parent_state.and_then(|state| {
        transaction.inputs.iter().try_fold(0_u64, |total, input| {
            state
                .utxos
                .get(&input.previous_output)
                .and_then(|output| total.checked_add(output.value))
        })
    });
    let fee = total_input.and_then(|input| input.checked_sub(total_output));
    LedgerTransactionView {
        id: hex(&transaction.id()),
        version: transaction.version,
        inputs: transaction
            .inputs
            .iter()
            .map(|input| {
                let mut view = input_view(
                    &input.previous_output,
                    &input.signer().map_or([0; 32], |signer| signer.public_key),
                    input.signature(),
                    parent_state,
                );
                view.owner = Some(hex(&input.owner()));
                (view.htlc_branch, view.preimage) = match &input.witness {
                    Witness::Key { .. } => (None, None),
                    Witness::HtlcClaim { preimage, .. } => {
                        (Some("claim".to_owned()), Some(hex(preimage)))
                    }
                    Witness::HtlcRefund { .. } => (Some("refund".to_owned()), None),
                };
                view
            })
            .collect(),
        outputs: transaction.outputs.iter().map(output_view).collect(),
        total_output,
        fee,
        fee_split: fee.map(|fee| {
            let (heartbeat, winner) = split_transaction_fees(fee);
            FeeSplitView {
                heartbeat_miner: FeeShareView {
                    value: heartbeat,
                    owner: None,
                },
                ledger_winner: FeeShareView {
                    value: winner,
                    owner: None,
                },
            }
        }),
    }
}

/// Consensus splits only the block's fee total. Attributing the running total keeps each
/// transaction within one unit of an even split and makes the shares sum to the paid amounts.
fn block_fee_split(
    fees_before: u64,
    fee: u64,
    heartbeat_miner: PublicKey,
    ledger_winner: Option<PublicKey>,
) -> FeeSplitView {
    let (heartbeat_before, _) = split_transaction_fees(fees_before);
    let (heartbeat_after, _) = split_transaction_fees(fees_before.saturating_add(fee));
    let heartbeat = heartbeat_after - heartbeat_before;
    FeeSplitView {
        heartbeat_miner: FeeShareView {
            value: heartbeat,
            owner: Some(hex(&address_from_public_key(&heartbeat_miner))),
        },
        ledger_winner: FeeShareView {
            value: fee - heartbeat,
            owner: ledger_winner.map(|key| hex(&address_from_public_key(&key))),
        },
    }
}

/// Fields shared by the block and mempool ticket views. `state` is what the ticket's inputs resolve
/// against, so the fee comes from the same state and helper consensus uses.
struct TicketViewParts {
    id: String,
    fee: Option<u64>,
    mining_public_key: String,
    lottery_seed: String,
    inputs: Vec<BlockInputView>,
    change: Option<BlockOutputView>,
}

fn ticket_view_parts(
    ticket: &TicketTransaction,
    state: Option<&crate::consensus::ConsensusState>,
) -> TicketViewParts {
    TicketViewParts {
        id: hex(&ticket.id()),
        fee: state.and_then(|state| ticket_fee(&state.utxos, ticket)),
        mining_public_key: hex(&ticket.mining_public_key),
        lottery_seed: hex(&ticket.lottery_seed),
        inputs: ticket
            .inputs
            .iter()
            .map(|input| {
                input_view(
                    &input.previous_output,
                    &input.public_key,
                    &input.signature,
                    state,
                )
            })
            .collect(),
        change: ticket.change.as_ref().map(output_view),
    }
}

fn input_view(
    previous_output: &OutPoint,
    public_key: &PublicKey,
    signature: &[u8],
    state: Option<&crate::consensus::ConsensusState>,
) -> BlockInputView {
    BlockInputView {
        transaction_id: hex(&previous_output.transaction_id),
        output_index: previous_output.output_index,
        public_key: hex(public_key),
        signature: hex(signature),
        value: state
            .and_then(|state| state.utxos.get(previous_output))
            .map(|output| output.value),
        owner: Some(hex(&address_from_public_key(public_key))),
        htlc_branch: None,
        preimage: None,
    }
}

fn output_view(output: &crate::consensus::Output) -> BlockOutputView {
    BlockOutputView {
        owner: hex(&output.owner),
        value: output.value,
    }
}

async fn submit_signed_transaction(
    State(state): State<ConsensusHttpState>,
    Json(transaction): Json<Transaction>,
) -> ApiResult<SubmissionResponse> {
    let mut node = state.node.lock().await;
    let id = transaction.id();
    let fee = node
        .submit_transaction(transaction)
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, error.to_string()))?;
    if let (Some(relay), Some(transaction)) = (&state.relay, node.pending_transaction(&id).cloned())
    {
        relay.transactions(vec![transaction]);
    }
    Ok(Json(SubmissionResponse { id: hex(&id), fee }))
}

async fn public_wallet_preflight() -> StatusCode {
    StatusCode::NO_CONTENT
}

async fn public_wallet_cors(request: Request, next: Next) -> Response {
    let origin = request.headers().get(header::ORIGIN).cloned();
    if let Some(value) = origin.as_ref()
        && !allowed_wallet_origin(value)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let preflight = request.method() == Method::OPTIONS;
    let mut response = next.run(request).await;
    if let Some(value) = origin {
        response
            .headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
        response
            .headers_mut()
            .insert(header::VARY, HeaderValue::from_static("Origin"));
    }
    if preflight {
        response.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, OPTIONS"),
        );
        response.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("content-type"),
        );
    }
    response
}

fn allowed_wallet_origin(origin: &HeaderValue) -> bool {
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    origin == "https://wallet.getiuna.org"
        || ["http://127.0.0.1:", "http://localhost:", "http://[::1]:"]
            .iter()
            .any(|prefix| origin.starts_with(prefix))
}

async fn iuna_ui_javascript() -> impl IntoResponse {
    javascript(include_str!("../../www/assets/iuna-ui.js"))
}

async fn alpine_javascript() -> impl IntoResponse {
    javascript(include_str!("../../www/assets/alpine.min.js"))
}

fn javascript(source: &'static str) -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        source,
    )
}

async fn mining_ticket_quote(
    State(state): State<ConsensusHttpState>,
    Query(query): Query<MiningTicketQuoteQuery>,
) -> ApiResult<MiningTicketQuote> {
    if !(1..=MAX_TICKET_DURATION).contains(&query.duration) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            format!("duration must be between 1 and {MAX_TICKET_DURATION} Heartbeats"),
        ));
    }
    let node = state.node.lock().await;
    let chain = node.chain().tip();
    let current_reward = subsidy(chain.ledger_blocks, chain.minted).map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "cannot calculate next Ledger reward",
        )
    })?;
    let current_minimum_budget =
        minimum_ticket_budget(query.duration, current_reward).map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "cannot calculate minimum ticket budget",
            )
        })?;
    let after_ledger_blocks = chain.ledger_blocks.checked_add(1).ok_or_else(|| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Ledger block count overflow",
        )
    })?;
    let after_minted = chain
        .minted
        .checked_add(current_reward)
        .ok_or_else(|| api_error(StatusCode::INTERNAL_SERVER_ERROR, "minted supply overflow"))?;
    let reward_after_same_heartbeat = subsidy(after_ledger_blocks, after_minted).map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "cannot calculate post-Ledger reward",
        )
    })?;
    let minimum_budget_after_same_heartbeat_ledger =
        minimum_ticket_budget(query.duration, reward_after_same_heartbeat).map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "cannot calculate post-Ledger ticket budget",
            )
        })?;
    let recommended_budget = current_minimum_budget.max(minimum_budget_after_same_heartbeat_ledger);
    let wallet = state.wallet.read().expect("wallet state lock poisoned");
    // While the wallet is locked the quote does not set the wallet's own tickets apart, so it
    // cannot reveal their weight.
    let mining_public_key = wallet.unlocked.as_ref().map(|wallet| wallet.public_key());
    let theoretical_automatic_budget = automatic_ticket_budget(
        chain,
        node.pending_tickets()
            .iter()
            .map(|ticket| ticket.mining_public_key),
        mining_public_key,
        query.duration,
    )
    .map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "cannot calculate automatic ticket budget",
        )
    })?;
    let automatic_budget = wallet
        .unlocked
        .as_ref()
        .map(|wallet| wallet.maximum_consolidating_ticket_budget(chain, &node.reserved_inputs(), 1))
        .transpose()
        .map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "cannot calculate available ticket budget",
            )
        })?
        .map_or(Some(theoretical_automatic_budget), |maximum| {
            (maximum >= recommended_budget).then(|| theoretical_automatic_budget.min(maximum))
        });
    let other_active_ticket_weight =
        other_active_ticket_weight(chain, mining_public_key).map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "cannot calculate competing ticket weight",
            )
        })?;
    Ok(Json(MiningTicketQuote {
        duration: query.duration,
        current_next_ledger_reward: current_reward,
        current_minimum_budget,
        minimum_budget_after_same_heartbeat_ledger,
        recommended_budget,
        automatic_budget,
        other_active_ticket_weight,
        heartbeat_target_seconds: HEARTBEAT_TARGET_INTERVAL_SECS,
        ledger_target_heartbeats: LEDGER_TARGET_INTERVAL_HEARTBEATS,
    }))
}

async fn index() -> impl IntoResponse {
    (
        [
            (
                "content-security-policy",
                "default-src 'self'; script-src 'self' 'unsafe-eval'; style-src 'unsafe-inline'; connect-src 'self' https://getiuna.org; object-src 'none'; base-uri 'none'; frame-ancestors 'none'",
            ),
            ("referrer-policy", "no-referrer"),
            ("x-content-type-options", "nosniff"),
        ],
        Html(INDEX_HTML),
    )
}

async fn status(State(state): State<ConsensusHttpState>) -> Json<OperatorStatus> {
    let mut node = state.node.lock().await;
    let chain = node.status();
    let reserved_inputs = node.reserved_inputs();
    let wallet = state.wallet.read().expect("wallet state lock poisoned");
    let unlocked = wallet.unlocked.as_ref();
    // The owner index is built once per tip; scanning every UTXO on each poll was not.
    let mut spendable_values = Vec::new();
    let wallet_totals = unlocked.map(|wallet| {
        wallet
            .owned_addresses()
            .iter()
            .flat_map(|owner| node.owned_outputs(owner))
            .fold(
                (0, 0, 0, 0),
                |(balance, spendable, outputs, spendable_outputs), (point, output)| {
                    let reserved = reserved_inputs.contains(&point);
                    if !reserved {
                        spendable_values.push(output.value);
                    }
                    (
                        balance + output.value,
                        spendable + if reserved { 0 } else { output.value },
                        outputs + 1,
                        spendable_outputs + usize::from(!reserved),
                    )
                },
            )
    });
    let wallet_transfer_limit = wallet_totals
        .is_some()
        .then(|| TransferLimit::from_values(spendable_values).into());
    let ledger_ticket_power = unlocked
        .map(|wallet| local_ledger_ticket_power(node.chain().tip(), Some(wallet.public_key())));
    let tip = node.chain().tip();
    let active_ticket_weight = local_ledger_ticket_power(tip, None);
    let next_ledger_reward = subsidy(tip.ledger_blocks, tip.minted).unwrap_or(0);
    let wallet_receive_address = unlocked.and_then(|wallet| {
        (0..crate::app::wallet_commands::WALLET_ADDRESS_SCAN_LIMIT)
            .map(|index| wallet.receive_address(index))
            .find(|address| !node.address_used(address))
    });
    Json(OperatorStatus {
        app_version: env!("CARGO_PKG_VERSION"),
        network: chain_params().id,
        network_name: chain_params().name,
        node_instance_id: state.node_instance_id.clone(),
        heartbeat_height: chain.height,
        tip_hash: hex(&chain.tip),
        ledger_blocks: chain.ledger_blocks,
        minted: chain.minted,
        tracked_mining_tickets: chain.tracked_tickets,
        utxos: chain.utxos,
        pending_ledger_transactions: node.pending_transaction_count(),
        pending_mining_tickets: node.pending_ticket_count(),
        wallet_exists: wallet.public_key.is_some(),
        wallet_public_key: unlocked.map(|wallet| hex(&wallet.public_key())),
        wallet_receive_address: wallet_receive_address.map(|address| hex(&address)),
        wallet_balance: wallet_totals.map(|totals| totals.0),
        wallet_spendable_balance: wallet_totals.map(|totals| totals.1),
        wallet_utxos: wallet_totals.map(|totals| totals.2),
        wallet_spendable_utxos: wallet_totals.map(|totals| totals.3),
        wallet_transfer_limit,
        wallet_unlocked: unlocked.is_some(),
        management_enabled: state.trusted_management || state.operator_token_hash.is_some(),
        management_requires_token: state.operator_token_hash.is_some(),
        heartbeat_mining_enabled: state.heartbeat_mining.load(Ordering::Relaxed),
        heartbeat_mining_workers: state.heartbeat_mining_workers.load(Ordering::Relaxed),
        heartbeat_mining_max_workers: max_mining_workers(),
        heartbeat_hashes: state.heartbeat_hashes.load(Ordering::Relaxed),
        ledger_ticket_power,
        active_ticket_weight,
        next_ledger_reward,
        heartbeat_target_seconds: HEARTBEAT_TARGET_INTERVAL_SECS,
        ledger_target_heartbeats: LEDGER_TARGET_INTERVAL_HEARTBEATS,
        ledger_mining_enabled: state.ledger_mining.load(Ordering::Relaxed),
        ledger_last_ticket_height: decode_ledger_ticket_height(
            state.ledger_last_ticket_height.load(Ordering::Relaxed),
        ),
        connected_peers: state.peers.connected().len(),
        p2p: p2p_settings_view(&state),
        target: hex(&node.chain().tip().tip_target),
        difficulty: difficulty_label(node.chain().tip().tip_target),
        pow_limit: hex(&MAX_TARGET),
    })
}

fn p2p_settings_view(state: &ConsensusHttpState) -> P2pSettingsView {
    let preference = state
        .p2p_preference
        .read()
        .expect("P2P preference lock poisoned")
        .clone();
    let runtime_public = !state.p2p_runtime_addr.ip().is_loopback();
    let restart_required = !state.p2p_command_line_override
        && (preference.public_enabled != runtime_public
            || preference.bind_port != state.p2p_runtime_addr.port());
    P2pSettingsView {
        public_enabled: if state.p2p_command_line_override {
            runtime_public
        } else {
            preference.public_enabled
        },
        bind_port: if state.p2p_command_line_override {
            state.p2p_runtime_addr.port()
        } else {
            preference.bind_port
        },
        public_address: preference.public_address,
        runtime_address: state.p2p_runtime_addr.to_string(),
        runtime_public,
        restart_required,
        command_line_override: state.p2p_command_line_override,
    }
}

/// Ticket weight of `public_key`, or of every ticket with `None`, in the lottery of the next
/// Heartbeat: the tip's own lottery is already decided by its hash.
fn local_ledger_ticket_power(state: &ConsensusState, public_key: Option<PublicKey>) -> u64 {
    let height = state.height.saturating_add(1);
    state
        .tickets
        .values()
        .filter(|ticket| public_key.is_none_or(|key| ticket.mining_public_key == key))
        .filter_map(|ticket| ticket.weight_at(height))
        .sum()
}

async fn peers(State(state): State<ConsensusHttpState>) -> Json<Vec<ConnectedPeer>> {
    Json(state.peers.connected())
}

async fn peer_targets(State(state): State<ConsensusHttpState>) -> Json<Vec<PeerTarget>> {
    Json(state.peers.targets())
}

#[derive(Debug, Deserialize)]
pub struct PeerChangeRequest {
    /// `add` or `remove`.
    pub action: String,
    /// `IP:port` or `host:port`.
    pub address: String,
}

async fn change_peer(
    State(state): State<ConsensusHttpState>,
    Json(request): Json<PeerChangeRequest>,
) -> ApiResult<Vec<PeerTarget>> {
    let address: PeerAddress = request
        .address
        .parse()
        .map_err(|error: anyhow::Error| api_error(StatusCode::BAD_REQUEST, error.to_string()))?;
    let result = match request.action.as_str() {
        "add" => state.peers.add_target(address),
        "remove" => state.peers.remove_target(address),
        _ => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "peer action must be add or remove",
            ));
        }
    };
    result.map_err(|error| api_error(StatusCode::CONFLICT, format!("{error:#}")))?;
    Ok(Json(state.peers.targets()))
}

async fn set_p2p_settings(
    State(state): State<ConsensusHttpState>,
    Json(request): Json<P2pSettingsRequest>,
) -> ApiResult<P2pSettingsView> {
    if request.bind_port == 0 {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "P2P port must be between 1 and 65535",
        ));
    }
    let public_address = request
        .public_address
        .as_deref()
        .map(str::trim)
        .filter(|address| !address.is_empty())
        .map(|address| {
            address
                .parse::<SocketAddr>()
                .map(|address| address.to_string())
                .map_err(|_| {
                    api_error(
                        StatusCode::BAD_REQUEST,
                        "public P2P address must be IP:port, for example 203.0.113.10:9444",
                    )
                })
        })
        .transpose()?;
    let preference = P2pPreference {
        public_enabled: request.public_enabled,
        bind_port: request.bind_port,
        public_address,
    };
    consensus_local_state::save_p2p(&state.p2p_preference_path, &preference)
        .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;
    *state
        .p2p_preference
        .write()
        .expect("P2P preference lock poisoned") = preference.clone();

    // Announcing is safe to change live, but only while a public listener is actually active.
    // Enabling or rebinding that listener still needs a process restart.
    let runtime_public = !state.p2p_runtime_addr.ip().is_loopback();
    let advertised = (runtime_public
        && (preference.public_enabled || state.p2p_command_line_override))
        .then(|| {
            preference
                .public_address
                .clone()
                .unwrap_or_else(|| format!("0.0.0.0:{}", state.p2p_runtime_addr.port()))
        })
        .and_then(|address| address.parse::<PeerAddress>().ok());
    state.p2p_advertisement.set(advertised);
    Ok(Json(p2p_settings_view(&state)))
}

/// The pool shows miners' IP addresses, so it is read through the operator API only.
async fn pool_status(State(state): State<ConsensusHttpState>) -> Json<PoolView> {
    Json(state.pool.view())
}

async fn set_pool_settings(
    State(state): State<ConsensusHttpState>,
    Json(request): Json<PoolSettingsRequest>,
) -> ApiResult<PoolView> {
    if request.enabled
        && state
            .wallet
            .read()
            .expect("wallet state lock poisoned")
            .public_key
            .is_none()
    {
        return Err(api_error(
            StatusCode::CONFLICT,
            "create the node wallet first: the pool's share is paid to it",
        ));
    }
    if request.port == state.p2p_runtime_addr.port() {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "the pool port must differ from the P2P port",
        ));
    }
    let saved = state.pool.preference();
    let stats_port = request.stats_port.unwrap_or(saved.stats_port);
    if stats_port == Some(state.p2p_runtime_addr.port()) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "the status page port must differ from the P2P port",
        ));
    }
    state
        .pool
        .set_preference(PoolPreference {
            enabled: request.enabled,
            port: request.port,
            mode: request.mode,
            fee_basis_points: request.fee_basis_points,
            payout_threshold: request.payout_threshold.unwrap_or(saved.payout_threshold),
            daily_loss_limit: request.daily_loss_limit.unwrap_or(saved.daily_loss_limit),
            stats_port,
        })
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, format!("{error:#}")))?;
    Ok(Json(state.pool.view()))
}

async fn release_pool_payouts(
    State(state): State<ConsensusHttpState>,
    Json(request): Json<PoolReleaseRequest>,
) -> ApiResult<PoolView> {
    state
        .pool
        .release(request.address.as_deref())
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, format!("{error:#}")))?;
    Ok(Json(state.pool.view()))
}

async fn set_heartbeat_mining(
    State(state): State<ConsensusHttpState>,
    Json(request): Json<HeartbeatMiningRequest>,
) -> ApiResult<HeartbeatMiningResponse> {
    let maximum = max_mining_workers();
    if !(1..=maximum).contains(&request.workers) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            format!("mining workers must be between 1 and {maximum}"),
        ));
    }
    let bootstrap_ticket_submitted = if request.enabled {
        let wallet = unlocked_wallet(&state)?;
        ensure_bootstrap_ticket(&state, wallet.public_key()).await?
    } else {
        false
    };
    state
        .heartbeat_mining
        .store(request.enabled, Ordering::Relaxed);
    state
        .heartbeat_mining_workers
        .store(request.workers, Ordering::Relaxed);
    save_mining_preference(&state);
    Ok(Json(HeartbeatMiningResponse {
        enabled: request.enabled,
        workers: request.workers,
        bootstrap_ticket_submitted,
    }))
}

async fn set_ledger_mining(
    State(state): State<ConsensusHttpState>,
    Json(request): Json<LedgerMiningRequest>,
) -> ApiResult<LedgerMiningResponse> {
    if request.enabled {
        let _ = unlocked_wallet(&state)?;
    }
    state
        .ledger_mining
        .store(request.enabled, Ordering::Relaxed);
    if request.enabled {
        state.ledger_last_ticket_height.store(0, Ordering::Relaxed);
    }
    save_mining_preference(&state);
    Ok(Json(LedgerMiningResponse {
        enabled: request.enabled,
    }))
}

fn save_mining_preference(state: &ConsensusHttpState) {
    let preference_path = consensus_local_state::mining_path(
        &state
            .wallet
            .read()
            .expect("wallet state lock poisoned")
            .path,
    );
    if let Err(error) = consensus_local_state::save_mining_from(&preference_path, || {
        let last_height = state.ledger_last_ticket_height.load(Ordering::Relaxed);
        MiningPreference {
            enabled: state.heartbeat_mining.load(Ordering::Relaxed),
            workers: state.heartbeat_mining_workers.load(Ordering::Relaxed),
            ledger_enabled: state.ledger_mining.load(Ordering::Relaxed),
            last_ledger_ticket_height: decode_ledger_ticket_height(last_height),
        }
    }) {
        eprintln!("saving mining preference failed: {error:#}");
    }
}

fn decode_ledger_ticket_height(encoded: u64) -> Option<u64> {
    encoded.checked_sub(1)
}

/// Public RFC 8032 test-vector secret behind `GENESIS_MINER`. It lives in this adapter,
/// not the consensus core, because only the bootstrap below spends it. Every network pins
/// `GENESIS_MINER`, so it works on each. Anyone else holding this public secret can spend the
/// output too, so the bootstrap only succeeds while nobody has taken it first.
const GENESIS_SECRET: [u8; 32] = [
    0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c, 0xc4,
    0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae, 0x7f, 0x60,
];

async fn ensure_bootstrap_ticket(
    state: &ConsensusHttpState,
    mining_public_key: [u8; 32],
) -> std::result::Result<bool, ApiErrorResponse> {
    let mut node = state.node.lock().await;
    let ticket = submit_bootstrap_ticket(&mut node, mining_public_key)
        .map_err(|error| api_error(StatusCode::CONFLICT, error.to_string()))?;
    let submitted = ticket.is_some();
    if let (Some(relay), Some(ticket)) = (&state.relay, ticket) {
        relay.tickets(vec![ticket]);
    }
    Ok(submitted)
}

/// Spends the public genesis output into the first Ledger ticket for `mining_public_key`, so a
/// fresh chain can start its Ledger without anyone holding coins yet. It does nothing
/// once any ticket exists, is pending or the genesis output has moved, so the HTTP toggle and
/// the miner loop (which also covers mining resumed from a saved preference) can both call it.
pub fn submit_bootstrap_ticket<R: ChainRepository>(
    node: &mut Node<R>,
    mining_public_key: PublicKey,
) -> anyhow::Result<Option<TicketTransaction>> {
    let chain = node.chain().tip();
    let genesis_owner = address_from_public_key(&GENESIS_MINER);
    if chain.minted != GENESIS_REWARD
        || !chain.tickets.is_empty()
        || node.pending_ticket_count() != 0
        || !chain
            .utxos
            .values()
            .any(|output| output.owner == genesis_owner)
    {
        return Ok(None);
    }
    let genesis_wallet = Wallet::from_seed(GENESIS_SECRET);
    let lottery_seed = tagged_hash(b"IUNA-BOOTSTRAP-TICKET-v1", &mining_public_key);
    let receipt = genesis_wallet.submit_ticket(
        node,
        TicketParameters {
            budget: GENESIS_REWARD - 1_000_000,
            duration: LEDGER_TARGET_INTERVAL_HEARTBEATS,
            fee: 1_000_000,
            mining_public_key,
            lottery_seed,
        },
    )?;
    Ok(node.pending_ticket(&receipt.id).cloned())
}

async fn access_wallet(
    State(state): State<ConsensusHttpState>,
    Json(request): Json<WalletAccessRequest>,
) -> Result<impl IntoResponse, ApiErrorResponse> {
    // New passwords are checked by the wallet store; unlocking accepts any existing password.
    if request.password.is_empty()
        || request.password.len() > consensus_wallet_store::MAX_PASSWORD_BYTES
    {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "wallet password must not be empty or longer than 1024 bytes",
        ));
    }
    let path = state
        .wallet
        .read()
        .expect("wallet state lock poisoned")
        .path
        .clone();
    let wallet_exists = path.exists();
    let action =
        request
            .action
            .as_deref()
            .unwrap_or(if wallet_exists { "unlock" } else { "create" });
    if wallet_exists && !matches!(action, "unlock" | "backup" | "change_password") {
        return Err(api_error(
            StatusCode::CONFLICT,
            "a wallet already exists on this node",
        ));
    }
    if !wallet_exists && matches!(action, "unlock" | "backup" | "change_password") {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "there is no wallet on this node yet",
        ));
    }
    if !matches!(
        action,
        "create" | "restore" | "unlock" | "backup" | "change_password"
    ) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "wallet action must be create, restore, unlock, backup, or change_password",
        ));
    }
    let password = request.password;
    let recovery_phrase = request.recovery_phrase;
    let new_password = request.new_password;
    let action = action.to_owned();
    let (wallet, generated_phrase) = tokio::task::spawn_blocking(move || match action.as_str() {
        "create" => consensus_wallet_store::create_recoverable(&path, &password)
            .map(|(wallet, phrase)| (wallet, Some(phrase))),
        "restore" => {
            let phrase = recovery_phrase.as_deref().unwrap_or("");
            consensus_wallet_store::restore(&path, &password, phrase).map(|wallet| (wallet, None))
        }
        "unlock" => consensus_wallet_store::load(&path, &password).map(|wallet| (wallet, None)),
        "change_password" => consensus_wallet_store::change_password(
            &path,
            &password,
            new_password.as_deref().unwrap_or(""),
        )
        .map(|wallet| (wallet, None)),
        "backup" => {
            let phrase = consensus_wallet_store::recovery_phrase(&path, &password)?;
            consensus_wallet_store::load(&path, &password).map(|wallet| (wallet, Some(phrase)))
        }
        _ => unreachable!(),
    })
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "wallet task failed"))?
    .map_err(|error| api_error(StatusCode::BAD_REQUEST, error.to_string()))?;
    let wallet = Arc::new(wallet);
    let public_key = wallet.public_key();
    let mut wallet_state = state.wallet.write().expect("wallet state lock poisoned");
    wallet_state.public_key = Some(public_key);
    wallet_state.unlocked = Some(wallet);
    // Mining that was left on before a restart resumes as soon as the wallet is unlocked.
    if let Ok(Some(preference)) =
        consensus_local_state::load_mining(&consensus_local_state::mining_path(&wallet_state.path))
    {
        if preference.enabled {
            state.heartbeat_mining_workers.store(
                preference.workers.clamp(1, max_mining_workers()),
                Ordering::Relaxed,
            );
            state.heartbeat_mining.store(true, Ordering::Relaxed);
        }
        state
            .ledger_mining
            .store(preference.ledger_enabled, Ordering::Relaxed);
        state.ledger_last_ticket_height.store(
            preference
                .last_ledger_ticket_height
                .and_then(|height| height.checked_add(1))
                .unwrap_or(0),
            Ordering::Relaxed,
        );
    }
    drop(wallet_state);
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CACHE_CONTROL,
        "no-store".parse().expect("valid cache header"),
    );
    Ok((
        headers,
        Json(WalletAccessResponse {
            created: !wallet_exists,
            public_key: hex(&public_key),
            recovery_phrase: generated_phrase,
        }),
    ))
}

async fn submit_transaction(
    State(state): State<ConsensusHttpState>,
    Json(request): Json<LedgerTransactionRequest>,
) -> ApiResult<SubmissionResponse> {
    let wallet = unlocked_wallet(&state)?;
    let recipient = decode_hex_32(&request.recipient, "recipient")
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, error.to_string()))?;
    let mut node = state.node.lock().await;
    let receipt = wallet
        .submit_transaction(&mut node, recipient, request.amount, request.fee)
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, error.to_string()))?;
    if let (Some(relay), Some(transaction)) =
        (&state.relay, node.pending_transaction(&receipt.id).cloned())
    {
        relay.transactions(vec![transaction]);
    }
    Ok(Json(SubmissionResponse {
        id: hex(&receipt.id),
        fee: receipt.fee,
    }))
}

fn bad_request(error: impl std::fmt::Display) -> ApiErrorResponse {
    api_error(StatusCode::BAD_REQUEST, error.to_string())
}

async fn swap_key(
    State(state): State<ConsensusHttpState>,
    Json(request): Json<SwapKeyRequest>,
) -> ApiResult<SwapKeyResponse> {
    let wallet = unlocked_wallet(&state)?;
    let payment_hash = decode_hex_32(&request.payment_hash, "payment hash").map_err(bad_request)?;
    Ok(Json(SwapKeyResponse {
        public_key: hex(&wallet.swap_key(&payment_hash).public_key),
    }))
}

async fn lock_htlc(
    State(state): State<ConsensusHttpState>,
    Json(request): Json<HtlcLockRequest>,
) -> ApiResult<HtlcLockResponse> {
    let wallet = unlocked_wallet(&state)?;
    let payment_hash = decode_hex_32(&request.payment_hash, "payment hash").map_err(bad_request)?;
    let recipient = decode_hex_32(&request.recipient, "recipient key").map_err(bad_request)?;
    let condition = wallet.htlc_condition(
        payment_hash,
        KeyRef::ed25519(recipient),
        request.timeout_height,
    );
    let mut node = state.node.lock().await;
    let receipt = wallet
        .submit_htlc_lock(&mut node, &condition, request.amount, request.fee)
        .map_err(bad_request)?;
    if let (Some(relay), Some(transaction)) =
        (&state.relay, node.pending_transaction(&receipt.id).cloned())
    {
        relay.transactions(vec![transaction]);
    }
    Ok(Json(HtlcLockResponse {
        id: hex(&receipt.id),
        fee: receipt.fee,
        output_index: 0,
        address: hex(&Condition::Htlc(condition.clone()).address()),
        condition: HtlcConditionJson::from_condition(&condition),
    }))
}

async fn claim_htlc(
    State(state): State<ConsensusHttpState>,
    Json(request): Json<HtlcSpendRequest>,
) -> ApiResult<SubmissionResponse> {
    let preimage = request
        .preimage
        .as_deref()
        .ok_or_else(|| bad_request("claiming an HTLC needs its preimage"))?;
    let preimage = decode_hex_32(preimage, "preimage").map_err(bad_request)?;
    spend_htlc(state, request, HtlcSpend::Claim { preimage }).await
}

async fn refund_htlc(
    State(state): State<ConsensusHttpState>,
    Json(request): Json<HtlcSpendRequest>,
) -> ApiResult<SubmissionResponse> {
    if request.preimage.is_some() {
        return Err(bad_request("a refund takes no preimage"));
    }
    spend_htlc(state, request, HtlcSpend::Refund).await
}

async fn spend_htlc(
    state: ConsensusHttpState,
    request: HtlcSpendRequest,
    spend: HtlcSpend,
) -> ApiResult<SubmissionResponse> {
    let wallet = unlocked_wallet(&state)?;
    let point = OutPoint {
        transaction_id: decode_hex_32(&request.transaction_id, "transaction id")
            .map_err(bad_request)?,
        output_index: request.output_index,
    };
    let condition = request.condition.to_condition().map_err(bad_request)?;
    let mut node = state.node.lock().await;
    let receipt = wallet
        .submit_htlc_spend(&mut node, point, &condition, spend, request.fee)
        .map_err(bad_request)?;
    if let (Some(relay), Some(transaction)) =
        (&state.relay, node.pending_transaction(&receipt.id).cloned())
    {
        relay.transactions(vec![transaction]);
    }
    Ok(Json(SubmissionResponse {
        id: hex(&receipt.id),
        fee: receipt.fee,
    }))
}

async fn htlc_status(
    State(state): State<ConsensusHttpState>,
    Path((transaction_id, output_index)): Path<(String, u32)>,
    Query(query): Query<HtlcStatusQuery>,
) -> ApiResult<HtlcStatusView> {
    let point = OutPoint {
        transaction_id: decode_hex_32(&transaction_id, "transaction id").map_err(bad_request)?,
        output_index,
    };
    let node = state.node.lock().await;
    // The mempool and the UTXO set answer for an HTLC of any age; only the block search is bounded.
    let from_height = query.from_height.max(
        node.chain()
            .tip()
            .height
            .saturating_sub(MAX_HTLC_STATUS_SEARCH),
    );
    Ok(Json(HtlcStatusView::from_status(
        node.htlc_status(&point, from_height),
    )))
}

async fn submit_ticket(
    State(state): State<ConsensusHttpState>,
    Json(request): Json<MiningTicketRequest>,
) -> ApiResult<SubmissionResponse> {
    let wallet = unlocked_wallet(&state)?;
    let mut lottery_seed = [0; 32];
    getrandom(&mut lottery_seed).map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "secure randomness is unavailable",
        )
    })?;
    let mut node = state.node.lock().await;
    let receipt = wallet
        .submit_ticket(
            &mut node,
            TicketParameters {
                budget: request.budget,
                duration: request.duration,
                fee: request.fee,
                mining_public_key: wallet.public_key(),
                lottery_seed,
            },
        )
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, error.to_string()))?;
    if let (Some(relay), Some(ticket)) = (&state.relay, node.pending_ticket(&receipt.id).cloned()) {
        relay.tickets(vec![ticket]);
    }
    Ok(Json(SubmissionResponse {
        id: hex(&receipt.id),
        fee: receipt.fee,
    }))
}

async fn mine_heartbeat(
    State(state): State<ConsensusHttpState>,
) -> ApiResult<MinedHeartbeatResponse> {
    let wallet = unlocked_wallet(&state)?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "system clock is invalid"))?
        .as_secs();
    let prepared = state
        .node
        .lock()
        .await
        .prepare_next()
        .map_err(|error| api_error(StatusCode::CONFLICT, error.to_string()))?;
    let timestamp = prepared
        .timestamp(timestamp)
        .map_err(|error| api_error(StatusCode::CONFLICT, error.to_string()))?;
    let mining_public_key = wallet.public_key();
    let workers = state.heartbeat_mining_workers.load(Ordering::Relaxed);
    let block = tokio::task::spawn_blocking(move || {
        prepared.mine_with_workers(timestamp, mining_public_key, workers)
    })
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "Hash mining task failed"))?
    .map_err(|error| api_error(StatusCode::CONFLICT, error.to_string()))?;
    let mut node = state.node.lock().await;
    let activated = node
        .submit_block(block.clone(), timestamp)
        .map_err(|error| api_error(StatusCode::CONFLICT, error.to_string()))?;
    if !activated {
        return Err(api_error(
            StatusCode::CONFLICT,
            "a competing Heartbeat reached the node first",
        ));
    }
    drop(node);
    if let Some(relay) = &state.relay {
        relay.heartbeat(&block);
    }
    Ok(Json(MinedHeartbeatResponse {
        hash: hex(&block.hash()),
        height: block.header.height,
    }))
}

pub fn operator_token_hash(token: &str) -> Result<[u8; 32]> {
    if !(32..=1_024).contains(&token.len()) {
        bail!("IUNA_OPERATOR_TOKEN must contain between 32 and 1024 bytes");
    }
    let mut hasher = Sha256::new();
    hasher.update(b"IUNA-OPERATOR-TOKEN-v1");
    hasher.update(token.as_bytes());
    Ok(hasher.finalize().into())
}

fn authorize(
    state: &ConsensusHttpState,
    headers: &HeaderMap,
) -> std::result::Result<(), ApiErrorResponse> {
    if state.trusted_management && state.operator_token_hash.is_none() {
        // Browsers always send Origin on POST. Requiring it to name this node's own
        // loopback Host rejects other localhost ports and DNS-rebound pages.
        let origin = headers
            .get(header::ORIGIN)
            .and_then(|value| value.to_str().ok());
        let host = headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok());
        return match (origin, host) {
            (Some(origin), Some(host)) if is_same_local_origin(origin, host) => Ok(()),
            _ => Err(api_error(StatusCode::FORBIDDEN, "untrusted request origin")),
        };
    }
    let expected = state.operator_token_hash.ok_or_else(|| {
        api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "management API is disabled",
        )
    })?;
    let supplied = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .and_then(|token| operator_token_hash(token).ok())
        .ok_or_else(|| api_error(StatusCode::UNAUTHORIZED, "authentication required"))?;
    if !constant_time_eq(&expected, &supplied) {
        return Err(api_error(
            StatusCode::UNAUTHORIZED,
            "authentication required",
        ));
    }
    Ok(())
}

/// Whether a browser `Origin` is the loopback page served from `host` itself. On port 80 the
/// browser sends neither origin nor host with a port, so both compare without one.
fn is_same_local_origin(origin: &str, host: &str) -> bool {
    origin.strip_prefix("http://").is_some_and(|authority| {
        authority.eq_ignore_ascii_case(host) && is_loopback_host(authority)
    })
}

async fn require_operator_auth(
    State(state): State<ConsensusHttpState>,
    request: Request,
    next: Next,
) -> Response {
    match authorize(&state, request.headers()) {
        Ok(()) => next.run(request).await,
        Err(error) => error.into_response(),
    }
}

fn unlocked_wallet(
    state: &ConsensusHttpState,
) -> std::result::Result<Arc<Wallet>, ApiErrorResponse> {
    state
        .wallet
        .read()
        .expect("wallet state lock poisoned")
        .unlocked
        .clone()
        .ok_or_else(|| api_error(StatusCode::LOCKED, "wallet is locked"))
}

fn api_error(status: StatusCode, message: impl Into<String>) -> (StatusCode, Json<ApiError>) {
    (
        status,
        Json(ApiError {
            error: message.into(),
        }),
    )
}

fn difficulty_label(target: [u8; 32]) -> String {
    let maximum = BigUint::from_bytes_be(&MAX_TARGET);
    let target = BigUint::from_bytes_be(&target);
    let ratio = (maximum + 1_u8).to_f64().unwrap_or(0.0) / (target + 1_u8).to_f64().unwrap_or(1.0);
    if ratio >= 100.0 {
        format!("{ratio:.0}×")
    } else {
        format!("{ratio:.2}×")
    }
}

fn constant_time_eq(left: &[u8; 32], right: &[u8; 32]) -> bool {
    left.iter()
        .zip(right)
        .fold(0_u8, |difference, (left, right)| {
            difference | (left ^ right)
        })
        == 0
}

pub(crate) fn decode_hex_32(value: &str, label: &str) -> Result<[u8; 32]> {
    if value.len() != 64 {
        bail!("{label} must be a 32-byte hexadecimal value");
    }
    let mut decoded = [0; 32];
    for (index, pair) in value.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        decoded[index] = (hex_nibble(pair[0], label)? << 4) | hex_nibble(pair[1], label)?;
    }
    Ok(decoded)
}

fn hex_nibble(value: u8, label: &str) -> Result<u8> {
    match value {
        b'0'..=b'9' => Ok(value - b'0'),
        b'a'..=b'f' => Ok(value - b'a' + 10),
        b'A'..=b'F' => Ok(value - b'A' + 10),
        _ => bail!("{label} contains invalid hexadecimal data"),
    }
}

#[derive(Debug, Default, Deserialize)]
struct HeartbeatsQuery {
    before_height: Option<u64>,
    limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
struct MetricsQuery {
    limit: Option<usize>,
}

async fn metrics(
    State(state): State<ConsensusHttpState>,
    Query(query): Query<MetricsQuery>,
) -> Result<Json<Vec<UiMetric>>, (StatusCode, String)> {
    let store = state.ui_store.clone();
    let limit = query.limit.map(|limit| limit.clamp(1, 1_000));
    match tokio::task::spawn_blocking(move || store.metrics(limit)).await {
        Ok(Ok(rows)) => Ok(Json(rows)),
        Ok(Err(error)) => Err((StatusCode::INTERNAL_SERVER_ERROR, error.to_string())),
        Err(error) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("metrics query task failed: {error}"),
        )),
    }
}

async fn heartbeats(
    State(state): State<ConsensusHttpState>,
    Query(query): Query<HeartbeatsQuery>,
) -> Result<Json<Vec<UiHeartbeat>>, (StatusCode, String)> {
    let store = state.ui_store.clone();
    let limit = query.limit.unwrap_or(200).clamp(1, 200);
    let before_height = query.before_height;
    let heartbeats =
        match tokio::task::spawn_blocking(move || store.heartbeats_before(before_height, limit))
            .await
        {
            Ok(Ok(heartbeats)) => heartbeats,
            Ok(Err(error)) => return Err((StatusCode::INTERNAL_SERVER_ERROR, error.to_string())),
            Err(error) => {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("screen-data query task failed: {error}"),
                ));
            }
        };
    Ok(Json(heartbeats))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        output.push(DIGITS[(byte >> 4) as usize] as char);
        output.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    output
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::{body::Body, http::Request};
    use tokio::sync::Mutex;
    use tower::ServiceExt;

    use super::*;
    use crate::{
        adapters::consensus_store::ConsensusChainStore,
        app::{consensus_node::Node, pool_policy::DEFAULT_PAYOUT_THRESHOLD},
        consensus::{PROTOCOL_VERSION, TrackedTicket, pinned_genesis},
    };

    #[test]
    fn local_ticket_power_counts_only_active_tickets_owned_by_this_wallet() {
        let (_, mut state) = pinned_genesis().unwrap();
        state.height = 10;
        state.tickets.insert(
            [1; 32],
            TrackedTicket {
                id: [1; 32],
                included_height: 4,
                budget: 100,
                duration: 10,
                mining_public_key: [7; 32],
                lottery_seed: [11; 32],
            },
        );
        state.tickets.insert(
            [2; 32],
            TrackedTicket {
                id: [2; 32],
                included_height: 4,
                budget: 200,
                duration: 10,
                mining_public_key: [8; 32],
                lottery_seed: [12; 32],
            },
        );
        state.tickets.insert(
            [3; 32],
            TrackedTicket {
                id: [3; 32],
                included_height: 10,
                budget: 1_000,
                duration: 10,
                mining_public_key: [7; 32],
                lottery_seed: [13; 32],
            },
        );

        // The tip's lottery is decided, so weight counts at the next height: a ticket whose last
        // slot is the tip is left out, and one whose first slot is the next Heartbeat counts.
        for (seed, included_height, duration) in [(4_u8, 3, 2), (5, 5, 10)] {
            state.tickets.insert(
                [seed; 32],
                TrackedTicket {
                    id: [seed; 32],
                    included_height,
                    budget: 4_000,
                    duration,
                    mining_public_key: [9; 32],
                    lottery_seed: [seed; 32],
                },
            );
        }

        assert_eq!(local_ledger_ticket_power(&state, Some([7; 32])), 10);
        assert_eq!(local_ledger_ticket_power(&state, Some([8; 32])), 20);
        assert_eq!(local_ledger_ticket_power(&state, Some([9; 32])), 400);
        assert_eq!(local_ledger_ticket_power(&state, None), 430);
    }

    #[test]
    fn transaction_activity_reports_the_wallet_balance_delta() {
        use crate::consensus::{Condition, Input, KeyRef, Output, Witness};

        let (_, mut state) = pinned_genesis().unwrap();
        let public_key = [9; 32];
        let owner = address_from_public_key(&public_key);
        let point = OutPoint {
            transaction_id: [8; 32],
            output_index: 0,
        };
        state.utxos.insert(
            point.clone(),
            Output {
                owner,
                value: 1_000,
            },
        );
        let transaction = Transaction {
            version: PROTOCOL_VERSION,
            inputs: vec![Input {
                previous_output: point,
                condition: Condition::Key(KeyRef::ed25519(public_key)),
                witness: Witness::Key {
                    signature: Vec::new(),
                },
            }],
            outputs: vec![
                Output {
                    owner: [7; 32],
                    value: 600,
                },
                Output { owner, value: 390 },
            ],
        };
        let item = transaction_activity(
            &BTreeSet::from([owner]),
            &transaction,
            Some(&state),
            &std::collections::BTreeMap::new(),
            Some(1),
            Some(2),
        )
        .unwrap();

        assert_eq!(item.kind, "sent");
        assert_eq!(item.amount, 610);
        assert_eq!(item.counterparty, Some(hex(&[7; 32])));
    }

    #[test]
    fn old_spends_are_priced_from_projected_input_values_without_a_state() {
        use crate::consensus::{Condition, Input, KeyRef, Output, Witness};

        let public_key = [9; 32];
        let owner = address_from_public_key(&public_key);
        let detail = serde_json::json!({
            "block_hash": hex(&[5; 32]),
            "height": 3,
            "rewards": {
                "heartbeat": {
                    "total": 0,
                    "ledger_transaction_fees": 0,
                    "ticket_inclusion_fees": 0,
                    "expenditure": 0,
                },
                "ledger": null,
            },
            "tickets": [],
            "ledger": {
                "candidate_hash": hex(&[0; 32]),
                "candidate_signature": null,
                "deadline_fallback": false,
                "winning_ticket_id": hex(&[0; 32]),
                "lottery_heartbeat": hex(&[0; 32]),
                "lottery_height": 0,
                "slot": 0,
                "transactions": [{
                    "id": hex(&[6; 32]),
                    "version": PROTOCOL_VERSION,
                    "inputs": [{
                        "transaction_id": hex(&[8; 32]),
                        "output_index": 0,
                        "public_key": hex(&public_key),
                        "signature": "",
                        "value": 1_000,
                    }],
                    "outputs": [],
                    "total_output": 990,
                    "fee": 10,
                    "fee_split": null,
                }],
            },
        });
        let projected = projected_input_values(&[detail.to_string()]);
        let block_outputs = &projected[&hex(&[5; 32])];
        let transaction = Transaction {
            version: PROTOCOL_VERSION,
            inputs: vec![Input {
                previous_output: OutPoint {
                    transaction_id: [8; 32],
                    output_index: 0,
                },
                condition: Condition::Key(KeyRef::ed25519(public_key)),
                witness: Witness::Key {
                    signature: Vec::new(),
                },
            }],
            outputs: vec![Output {
                owner: [7; 32],
                value: 990,
            }],
        };

        let item = transaction_activity(
            &BTreeSet::from([owner]),
            &transaction,
            None,
            block_outputs,
            Some(3),
            Some(4),
        )
        .unwrap();
        assert_eq!(item.kind, "sent");
        assert_eq!(item.amount, 1_000);
    }

    #[test]
    fn activity_pages_continue_at_a_whole_heartbeat_boundary() {
        let mut chain = Chain::from_genesis().unwrap();
        let timestamp = chain.tip().tip_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        let block = crate::consensus::mine_child(chain.tip(), timestamp, [9; 32], Vec::new(), None)
            .unwrap()
            .0;
        assert!(chain.submit(block, timestamp).unwrap());
        let rewards = BTreeMap::from([(
            hex(&chain.tip().tip),
            WalletRewards {
                heartbeat: 7,
                ledger: 0,
            },
        )]);

        let canonical = [
            crate::consensus::chain_params().genesis_hash,
            chain.tip().tip,
        ];
        let tip = chain.tip().tip;
        let (scanned, newest, cursor) = confirmed_wallet_activity(
            &chain,
            &BTreeSet::new(),
            &rewards,
            &BTreeMap::new(),
            activity_start(&canonical, tip, None),
            1,
        );
        assert_eq!(scanned, 1);
        assert_eq!(newest.len(), 1);
        assert_eq!(newest[0].kind, "heartbeat_reward");
        assert_eq!(cursor, Some(1));

        let (scanned, older, cursor) = confirmed_wallet_activity(
            &chain,
            &BTreeSet::new(),
            &rewards,
            &BTreeMap::new(),
            activity_start(&canonical, tip, cursor),
            1,
        );
        assert_eq!(scanned, 1);
        assert!(older.is_empty());
        assert_eq!(cursor, None);

        // Pages are found by height: below genesis there is nothing, above the tip starts there.
        assert_eq!(activity_start(&canonical, tip, Some(0)), None);
        assert_eq!(
            activity_start(&canonical, tip, Some(1)),
            Some(crate::consensus::chain_params().genesis_hash)
        );
        assert_eq!(activity_start(&canonical, tip, Some(2)), Some(tip));
        assert_eq!(activity_start(&canonical, tip, Some(u64::MAX)), Some(tip));
    }

    #[tokio::test]
    async fn status_uses_public_heartbeat_and_ledger_vocabulary() {
        let directory = tempfile::tempdir().unwrap();
        let node =
            Node::open(ConsensusChainStore::open(directory.path().join("chain.sqlite3")).unwrap())
                .unwrap();
        let ui_store = ConsensusUiStore::open(directory.path().join("ui.sqlite3")).unwrap();
        ui_store.project(node.chain()).unwrap();
        let state = ConsensusHttpState {
            node_instance_id: "00112233445566778899aabbccddeeff".to_owned(),
            node: Arc::new(Mutex::new(node)),
            ui_store,
            wallet: wallet_state(&directory, None),
            operator_token_hash: None,
            trusted_management: false,
            relay: None,
            peers: PeerRegistry::default(),
            heartbeat_mining: Arc::new(AtomicBool::new(false)),
            heartbeat_mining_workers: Arc::new(AtomicUsize::new(1)),
            heartbeat_hashes: Arc::new(AtomicU64::new(0)),
            ledger_mining: Arc::new(AtomicBool::new(false)),
            ledger_last_ticket_height: Arc::new(AtomicU64::new(0)),
            p2p_preference: Arc::new(RwLock::new(P2pPreference::default())),
            p2p_preference_path: consensus_local_state::p2p_path(directory.path()),
            p2p_runtime_addr: "127.0.0.1:9444".parse().unwrap(),
            p2p_command_line_override: false,
            p2p_advertisement: P2pAdvertisement::default(),
            pool: PoolHandle::default(),
        };
        let response = router(state.clone())
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().contains_key("content-security-policy"));
        let policy = response.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .to_owned();
        // Alpine needs eval; the page has no inline scripts, so inline script stays blocked.
        let script_src = policy
            .split(';')
            .find(|directive| directive.trim_start().starts_with("script-src"))
            .unwrap();
        assert!(script_src.contains("'unsafe-eval'"));
        assert!(!script_src.contains("'unsafe-inline'"));
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(
            String::from_utf8(bytes.to_vec())
                .unwrap()
                .contains("Heartbeat chain")
        );

        let response = router(state.clone())
            .oneshot(
                Request::get("/assets/iuna-ui.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/javascript; charset=utf-8"
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(
            String::from_utf8(bytes.to_vec())
                .unwrap()
                .contains("setHeartbeatMining")
        );

        let response = router(state.clone())
            .oneshot(Request::get("/api/status").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), 200);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["network"], chain_params().id);
        assert_eq!(json["network_name"], chain_params().name);
        assert_eq!(json["heartbeat_height"], 0);
        assert_eq!(json["ledger_blocks"], 0);
        assert_eq!(json["wallet_unlocked"], false);
        assert_eq!(json["wallet_balance"], serde_json::Value::Null);
        assert_eq!(json["app_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(json["wallet_utxos"], serde_json::Value::Null);
        assert_eq!(json["wallet_spendable_utxos"], serde_json::Value::Null);
        assert_eq!(json["wallet_spendable_balance"], serde_json::Value::Null);
        assert_eq!(json["heartbeat_hashes"], 0);
        assert_eq!(json["ledger_ticket_power"], serde_json::Value::Null);
        assert!(json.get("l1_blocks").is_none());
        assert!(json.get("l2_blocks").is_none());

        let response = router(state.clone())
            .oneshot(Request::get("/api/heartbeats").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json[0]["height"], 0);
        assert_eq!(json[0]["has_ledger_block"], false);

        let response = router(state.clone())
            .oneshot(
                Request::get("/api/heartbeats?limit=1&before_height=0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json, serde_json::json!([]));

        let response = router(state.clone())
            .oneshot(
                Request::get("/api/metrics?limit=100")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json[0]["height"], 0);
        assert!(json[0]["heartbeat_bytes"].as_u64().unwrap() > 0);
        assert!(json[0].get("chain_bytes").is_some());
        assert!(json[0].get("minted").is_some());
        assert!(json[0].get("utxos").is_some());
        assert!(json[0].get("block_hash").is_none());
        assert!(json[0].get("miner_public_key").is_none());

        let response = router(state.clone())
            .oneshot(
                Request::get("/api/mining-ticket-quote?duration=60")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let quote: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(quote["duration"], 60);
        assert_eq!(quote["heartbeat_target_seconds"], 60);
        assert_eq!(quote["ledger_target_heartbeats"], 10);
        assert_eq!(
            quote["current_minimum_budget"],
            minimum_ticket_budget(60, quote["current_next_ledger_reward"].as_u64().unwrap())
                .unwrap()
        );
        assert!(
            quote["recommended_budget"].as_u64().unwrap()
                >= quote["current_minimum_budget"].as_u64().unwrap()
        );
        assert!(
            quote["automatic_budget"].as_u64().unwrap()
                >= quote["recommended_budget"].as_u64().unwrap()
        );
        assert_eq!(quote["other_active_ticket_weight"], 0);

        let response = router(state)
            .oneshot(
                Request::get("/api/mining-ticket-quote?duration=0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn management_routes_require_authentication_and_an_unlocked_wallet() {
        const TOKEN: &str = "0123456789abcdef0123456789abcdef";
        let directory = tempfile::tempdir().unwrap();
        let node =
            Node::open(ConsensusChainStore::open(directory.path().join("chain.sqlite3")).unwrap())
                .unwrap();
        let state = ConsensusHttpState {
            node_instance_id: "00112233445566778899aabbccddeeff".to_owned(),
            node: Arc::new(Mutex::new(node)),
            ui_store: ConsensusUiStore::open(directory.path().join("ui.sqlite3")).unwrap(),
            wallet: wallet_state(&directory, None),
            operator_token_hash: Some(operator_token_hash(TOKEN).unwrap()),
            trusted_management: false,
            relay: None,
            peers: PeerRegistry::default(),
            heartbeat_mining: Arc::new(AtomicBool::new(false)),
            heartbeat_mining_workers: Arc::new(AtomicUsize::new(1)),
            heartbeat_hashes: Arc::new(AtomicU64::new(0)),
            ledger_mining: Arc::new(AtomicBool::new(false)),
            ledger_last_ticket_height: Arc::new(AtomicU64::new(0)),
            p2p_preference: Arc::new(RwLock::new(P2pPreference::default())),
            p2p_preference_path: consensus_local_state::p2p_path(directory.path()),
            p2p_runtime_addr: "127.0.0.1:9444".parse().unwrap(),
            p2p_command_line_override: false,
            p2p_advertisement: P2pAdvertisement::default(),
            pool: PoolHandle::default(),
        };
        let body = serde_json::json!({
            "recipient": hex(&[91; 32]),
            "amount": 1,
            "fee": 0
        })
        .to_string();

        let response = router(state.clone())
            .oneshot(json_request(
                "/api/ledger-transactions",
                "not-json".to_string(),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let mut disabled = state.clone();
        disabled.operator_token_hash = None;
        let response = router(disabled)
            .oneshot(json_request(
                "/api/ledger-transactions",
                body.clone(),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

        let oversized = serde_json::json!({
            "recipient": "a".repeat(5_000),
            "amount": 1,
            "fee": 0
        })
        .to_string();
        let response = router(state.clone())
            .oneshot(json_request(
                "/api/ledger-transactions",
                oversized,
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let response = router(state)
            .oneshot(json_request("/api/ledger-transactions", body, Some(TOKEN)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::LOCKED);
    }

    #[test]
    fn token_hashes_match_only_when_every_byte_does() {
        let hash = [7; 32];
        assert!(constant_time_eq(&hash, &hash));
        for index in 0..32 {
            for bit in 0..8 {
                let mut other = hash;
                other[index] ^= 1 << bit;
                assert!(!constant_time_eq(&hash, &other), "byte {index}, bit {bit}");
            }
        }
    }

    #[tokio::test]
    async fn every_management_route_refuses_a_wrong_or_malformed_token() {
        const TOKEN: &str = "0123456789abcdef0123456789abcdef";
        const ROUTES: [&str; 14] = [
            "/api/wallet",
            "/api/wallet/addresses",
            "/api/ledger-transactions",
            "/api/wallet/swap-key",
            "/api/wallet/htlc",
            "/api/wallet/htlc/claim",
            "/api/wallet/htlc/refund",
            "/api/mining-tickets",
            "/api/hash-mining",
            "/api/ledger-mining",
            "/api/peers",
            "/api/settings/p2p",
            "/api/pool",
            "/api/hash-mining/heartbeat",
        ];
        let directory = tempfile::tempdir().unwrap();
        let mut state = management_state(&directory, Arc::new(Wallet::from_seed([42; 32])), TOKEN);
        // A same-origin loopback request does not stand in for the token once one is set.
        state.trusted_management = true;
        let body = serde_json::json!({ "enabled": false, "workers": 2 }).to_string();
        let mut last_byte_changed = TOKEN.to_owned();
        last_byte_changed.replace_range(31.., "e");
        let authorizations = [
            format!("Bearer {last_byte_changed}"),
            format!("Bearer {TOKEN}x"),
            format!("Bearer {}", &TOKEN[..31]),
            format!("bearer {TOKEN}"),
            format!("Basic {TOKEN}"),
            format!("Bearer  {TOKEN}"),
            TOKEN.to_owned(),
        ];
        for route in ROUTES {
            for authorization in &authorizations {
                let request = Request::post(route)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::HOST, "127.0.0.1:8080")
                    .header(header::ORIGIN, "http://127.0.0.1:8080")
                    .header(header::AUTHORIZATION, authorization)
                    .body(Body::from(body.clone()))
                    .unwrap();
                let response = router(state.clone()).oneshot(request).await.unwrap();
                assert_eq!(
                    response.status(),
                    StatusCode::UNAUTHORIZED,
                    "{route} with {authorization:?}"
                );
            }
            let response = router(state.clone())
                .oneshot(local_json_request(route, body.clone()))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{route} without a token"
            );
        }
        assert_eq!(state.heartbeat_mining_workers.load(Ordering::Relaxed), 1);

        // The same request with the right token reaches the handler.
        let response = router(state.clone())
            .oneshot(json_request("/api/hash-mining", body, Some(TOKEN)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(state.heartbeat_mining_workers.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn reward_splits_paying_the_wallet_count_as_its_heartbeat_rewards() {
        let detail = |hash: &str, total: u64, split: serde_json::Value| {
            serde_json::json!({
                "block_hash": hash,
                "height": 7,
                "rewards": {
                    "heartbeat": {
                        "total": total,
                        "ledger_transaction_fees": 0,
                        "ticket_inclusion_fees": total,
                        "expenditure": 0
                    },
                    "ledger": null
                },
                "tickets": [],
                "ledger": null,
                "reward_split": split,
            })
            .to_string()
        };
        let mine = [0x11; 32];
        let details = [
            detail(
                "aa",
                1_000,
                serde_json::json!([
                    { "address": hex(&mine), "basis_points": 9_750 },
                    { "address": hex(&[0x22; 32]), "basis_points": 100 },
                ]),
            ),
            detail("bb", 1_000, serde_json::json!([])),
            detail(
                "cc",
                1_000,
                serde_json::json!([{ "address": hex(&[0x22; 32]), "basis_points": 10_000 }]),
            ),
        ];
        // The wallet's miner key also kept the rest of block aa.
        let mut rewards = BTreeMap::from([(
            "aa".to_owned(),
            WalletRewards {
                heartbeat: 15,
                ledger: 0,
            },
        )]);
        add_split_rewards(&mut rewards, &details, &BTreeSet::from([mine]));
        assert_eq!(
            rewards,
            BTreeMap::from([(
                "aa".to_owned(),
                WalletRewards {
                    heartbeat: 15 + 975,
                    ledger: 0,
                },
            )])
        );
    }

    #[test]
    fn a_pool_release_with_a_misspelled_field_is_refused() {
        let parse = serde_json::from_str::<PoolReleaseRequest>;
        assert!(parse(r#"{"adress":"ab"}"#).is_err());
        assert_eq!(
            parse(r#"{"address":"ab"}"#).unwrap().address.as_deref(),
            Some("ab")
        );
        assert_eq!(parse("{}").unwrap().address, None);
    }

    #[tokio::test]
    async fn pool_settings_are_checked_saved_and_reported() {
        const TOKEN: &str = "0123456789abcdef0123456789abcdef";
        let directory = tempfile::tempdir().unwrap();
        let mut state = management_state(&directory, Arc::new(Wallet::from_seed([42; 32])), TOKEN);
        state.pool = PoolHandle::new(
            PoolPreference::default(),
            Some(consensus_local_state::pool_path(directory.path())),
        );
        let post = |state: &ConsensusHttpState, body: serde_json::Value| {
            router(state.clone()).oneshot(json_request("/api/pool", body.to_string(), Some(TOKEN)))
        };

        for (body, status) in [
            (
                serde_json::json!({ "enabled": true, "port": 3333, "fee_basis_points": 10_001 }),
                StatusCode::BAD_REQUEST,
            ),
            (
                serde_json::json!({ "enabled": true, "port": 0, "fee_basis_points": 0 }),
                StatusCode::BAD_REQUEST,
            ),
            (
                serde_json::json!({ "enabled": true, "port": 9444, "fee_basis_points": 0 }),
                StatusCode::BAD_REQUEST,
            ),
            (
                serde_json::json!({
                    "enabled": true,
                    "port": 3333,
                    "mode": "fpps",
                    "fee_basis_points": 0,
                    "payout_threshold": 999_999,
                }),
                StatusCode::BAD_REQUEST,
            ),
            // The status page needs a port of its own.
            (
                serde_json::json!({
                    "enabled": true, "port": 3333, "fee_basis_points": 0, "stats_port": 3333,
                }),
                StatusCode::BAD_REQUEST,
            ),
            (
                serde_json::json!({
                    "enabled": true, "port": 3333, "fee_basis_points": 0, "stats_port": 9444,
                }),
                StatusCode::BAD_REQUEST,
            ),
            (
                serde_json::json!({
                    "enabled": true, "port": 3333, "fee_basis_points": 0, "stats_port": 0,
                }),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            assert_eq!(post(&state, body).await.unwrap().status(), status);
        }
        assert_eq!(
            consensus_local_state::load_pool(directory.path()).unwrap(),
            PoolPreference::default()
        );

        // Closed, so the test opens no port, but saved as given.
        let response = post(
            &state,
            serde_json::json!({ "enabled": false, "port": 3334, "fee_basis_points": 150 }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let view: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(view["port"], 3334);
        assert_eq!(view["fee_basis_points"], 150);
        assert_eq!(view["mode"], "solo");
        assert_eq!(view["activation_height"], chain_params().stratum_pow_height);
        assert_eq!(
            consensus_local_state::load_pool(directory.path()).unwrap(),
            PoolPreference {
                enabled: false,
                port: 3334,
                mode: PoolMode::Solo,
                fee_basis_points: 150,
                payout_threshold: DEFAULT_PAYOUT_THRESHOLD,
                daily_loss_limit: Some(crate::app::pool_policy::DEFAULT_DAILY_LOSS_LIMIT),
                stats_port: None,
            }
        );

        // FPPS and its threshold are saved too; a later request without one keeps it.
        for body in [
            serde_json::json!({
                "enabled": false, "port": 3334, "mode": "fpps", "fee_basis_points": 150,
                "payout_threshold": 50_000_000,
            }),
            serde_json::json!({
                "enabled": false, "port": 3334, "mode": "fpps", "fee_basis_points": 150,
            }),
        ] {
            assert_eq!(post(&state, body).await.unwrap().status(), StatusCode::OK);
            let saved = consensus_local_state::load_pool(directory.path()).unwrap();
            assert_eq!(
                (saved.mode, saved.payout_threshold),
                (PoolMode::Fpps, 50_000_000)
            );
        }

        // So is the daily limit, which null lifts; one that could pay nobody is refused.
        for (limit, saved) in [
            (Some(serde_json::json!(5_000_000)), Some(5_000_000)),
            (None, Some(5_000_000)),
            (Some(serde_json::Value::Null), None),
        ] {
            let mut body =
                serde_json::json!({ "enabled": false, "port": 3334, "fee_basis_points": 150 });
            if let Some(limit) = limit {
                body["daily_loss_limit"] = limit;
            }
            assert_eq!(post(&state, body).await.unwrap().status(), StatusCode::OK);
            assert_eq!(
                consensus_local_state::load_pool(directory.path())
                    .unwrap()
                    .daily_loss_limit,
                saved
            );
        }
        let refused = serde_json::json!({
            "enabled": false, "port": 3334, "fee_basis_points": 150, "daily_loss_limit": 999_999,
        });
        assert_eq!(
            post(&state, refused).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );

        // The status page's port is kept when left out, and null switches the page off.
        for (port, saved) in [
            (Some(serde_json::json!(3335)), Some(3335)),
            (None, Some(3335)),
            (Some(serde_json::Value::Null), None),
        ] {
            let mut body =
                serde_json::json!({ "enabled": false, "port": 3334, "fee_basis_points": 150 });
            if let Some(port) = port {
                body["stats_port"] = port;
            }
            assert_eq!(post(&state, body).await.unwrap().status(), StatusCode::OK);
            assert_eq!(
                consensus_local_state::load_pool(directory.path())
                    .unwrap()
                    .stats_port,
                saved
            );
        }

        // The fee goes to the node wallet, so there must be one.
        state.wallet.write().unwrap().public_key = None;
        let response = post(
            &state,
            serde_json::json!({ "enabled": true, "port": 3334, "fee_basis_points": 150 }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn public_node_settings_persist_announce_live_and_report_listener_restart() {
        const TOKEN: &str = "0123456789abcdef0123456789abcdef";
        let directory = tempfile::tempdir().unwrap();
        let mut state = management_state(&directory, Arc::new(Wallet::from_seed([42; 32])), TOKEN);
        state.p2p_runtime_addr = "0.0.0.0:9444".parse().unwrap();

        let response = router(state.clone())
            .oneshot(json_request(
                "/api/settings/p2p",
                serde_json::json!({
                    "public_enabled": true,
                    "bind_port": 9444,
                    "public_address": "203.0.113.10:9444",
                })
                .to_string(),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(saved["restart_required"], false);
        assert_eq!(
            state.p2p_advertisement.get().unwrap().as_str(),
            "203.0.113.10:9444"
        );
        assert_eq!(
            consensus_local_state::load_p2p(directory.path())
                .unwrap()
                .public_address
                .as_deref(),
            Some("203.0.113.10:9444")
        );

        let response = router(state.clone())
            .oneshot(json_request(
                "/api/settings/p2p",
                serde_json::json!({
                    "public_enabled": true,
                    "bind_port": 9555,
                    "public_address": "203.0.113.10:9555",
                })
                .to_string(),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(saved["restart_required"], true);

        let response = router(state)
            .oneshot(json_request(
                "/api/settings/p2p",
                serde_json::json!({
                    "public_enabled": true,
                    "bind_port": 9555,
                    "public_address": "not an address",
                })
                .to_string(),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn trusted_local_setup_creates_and_unlocks_an_encrypted_wallet() {
        let directory = tempfile::tempdir().unwrap();
        let node =
            Node::open(ConsensusChainStore::open(directory.path().join("chain.sqlite3")).unwrap())
                .unwrap();
        let state = ConsensusHttpState {
            node_instance_id: "00112233445566778899aabbccddeeff".to_owned(),
            node: Arc::new(Mutex::new(node)),
            ui_store: ConsensusUiStore::open(directory.path().join("ui.sqlite3")).unwrap(),
            wallet: wallet_state(&directory, None),
            operator_token_hash: None,
            trusted_management: true,
            relay: None,
            peers: PeerRegistry::default(),
            heartbeat_mining: Arc::new(AtomicBool::new(false)),
            heartbeat_mining_workers: Arc::new(AtomicUsize::new(1)),
            heartbeat_hashes: Arc::new(AtomicU64::new(0)),
            ledger_mining: Arc::new(AtomicBool::new(false)),
            ledger_last_ticket_height: Arc::new(AtomicU64::new(0)),
            p2p_preference: Arc::new(RwLock::new(P2pPreference::default())),
            p2p_preference_path: consensus_local_state::p2p_path(directory.path()),
            p2p_runtime_addr: "127.0.0.1:9444".parse().unwrap(),
            p2p_command_line_override: false,
            p2p_advertisement: P2pAdvertisement::default(),
            pool: PoolHandle::default(),
        };
        let response = router(state.clone())
            .oneshot(local_json_request(
                "/api/wallet",
                serde_json::json!({ "password": "correct horse", "action": "create" }).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let wallet: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(wallet["created"], true);
        assert_eq!(wallet["public_key"].as_str().unwrap().len(), 64);
        assert_eq!(
            wallet["recovery_phrase"]
                .as_str()
                .unwrap()
                .split_whitespace()
                .count(),
            24
        );
        assert!(directory.path().join("wallet.json").exists());

        let response = router(state.clone())
            .oneshot(local_json_request(
                "/api/wallet",
                serde_json::json!({ "password": "correct horse", "action": "backup" }).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let backup: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            backup["recovery_phrase"].as_str().unwrap(),
            wallet["recovery_phrase"].as_str().unwrap()
        );

        let response = router(state.clone())
            .oneshot(local_json_request(
                "/api/wallet",
                serde_json::json!({
                    "password": "correct horse",
                    "action": "change_password",
                    "new_password": "battery staple",
                })
                .to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = router(state.clone())
            .oneshot(local_json_request(
                "/api/wallet",
                serde_json::json!({ "password": "correct horse", "action": "backup" }).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "old password no longer works"
        );

        let response = router(state)
            .oneshot(Request::get("/api/status").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let status: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status["wallet_unlocked"], true);
        assert_eq!(status["wallet_receive_address"].as_str().unwrap().len(), 64);
        assert_ne!(
            status["wallet_receive_address"],
            status["wallet_public_key"]
        );
        assert_eq!(status["management_enabled"], true);
        assert_eq!(status["management_requires_token"], false);
    }

    #[tokio::test]
    async fn trusted_local_setup_restores_a_recovery_phrase() {
        let directory = tempfile::tempdir().unwrap();
        let node =
            Node::open(ConsensusChainStore::open(directory.path().join("chain.sqlite3")).unwrap())
                .unwrap();
        let state = ConsensusHttpState {
            node_instance_id: "00112233445566778899aabbccddeeff".to_owned(),
            node: Arc::new(Mutex::new(node)),
            ui_store: ConsensusUiStore::open(directory.path().join("ui.sqlite3")).unwrap(),
            wallet: wallet_state(&directory, None),
            operator_token_hash: None,
            trusted_management: true,
            relay: None,
            peers: PeerRegistry::default(),
            heartbeat_mining: Arc::new(AtomicBool::new(false)),
            heartbeat_mining_workers: Arc::new(AtomicUsize::new(1)),
            heartbeat_hashes: Arc::new(AtomicU64::new(0)),
            ledger_mining: Arc::new(AtomicBool::new(false)),
            ledger_last_ticket_height: Arc::new(AtomicU64::new(0)),
            p2p_preference: Arc::new(RwLock::new(P2pPreference::default())),
            p2p_preference_path: consensus_local_state::p2p_path(directory.path()),
            p2p_runtime_addr: "127.0.0.1:9444".parse().unwrap(),
            p2p_command_line_override: false,
            p2p_advertisement: P2pAdvertisement::default(),
            pool: PoolHandle::default(),
        };
        let phrase = format!("{} art", vec!["abandon"; 23].join(" "));
        let response = router(state)
            .oneshot(local_json_request(
                "/api/wallet",
                serde_json::json!({
                    "password": "restored password",
                    "action": "restore",
                    "recovery_phrase": phrase,
                })
                .to_string(),
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let wallet: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            wallet["public_key"],
            "3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29"
        );
        assert!(wallet.get("recovery_phrase").is_none());
    }

    #[tokio::test]
    async fn trusted_local_management_rejects_cross_origin_browser_requests() {
        let directory = tempfile::tempdir().unwrap();
        let node =
            Node::open(ConsensusChainStore::open(directory.path().join("chain.sqlite3")).unwrap())
                .unwrap();
        let state = ConsensusHttpState {
            node_instance_id: "00112233445566778899aabbccddeeff".to_owned(),
            node: Arc::new(Mutex::new(node)),
            ui_store: ConsensusUiStore::open(directory.path().join("ui.sqlite3")).unwrap(),
            wallet: wallet_state(&directory, Some(Arc::new(Wallet::from_seed([42; 32])))),
            operator_token_hash: None,
            trusted_management: true,
            relay: None,
            peers: PeerRegistry::default(),
            heartbeat_mining: Arc::new(AtomicBool::new(false)),
            heartbeat_mining_workers: Arc::new(AtomicUsize::new(1)),
            heartbeat_hashes: Arc::new(AtomicU64::new(0)),
            ledger_mining: Arc::new(AtomicBool::new(false)),
            ledger_last_ticket_height: Arc::new(AtomicU64::new(0)),
            p2p_preference: Arc::new(RwLock::new(P2pPreference::default())),
            p2p_preference_path: consensus_local_state::p2p_path(directory.path()),
            p2p_runtime_addr: "127.0.0.1:9444".parse().unwrap(),
            p2p_command_line_override: false,
            p2p_advertisement: P2pAdvertisement::default(),
            pool: PoolHandle::default(),
        };
        for (origin, host) in [
            (Some("https://malicious.example"), "127.0.0.1:8080"),
            // Another local web server on a different port.
            (Some("http://localhost:5173"), "127.0.0.1:8080"),
            // DNS rebinding: the page origin matches Host, but Host is not loopback.
            (Some("http://rebind.example:8080"), "rebind.example:8080"),
            // Requests without Origin are not browser requests from this interface.
            (None, "127.0.0.1:8080"),
        ] {
            let mut builder =
                Request::post("/api/hash-mining/heartbeat").header(header::HOST, host);
            if let Some(origin) = origin {
                builder = builder.header(header::ORIGIN, origin);
            }
            let response = router(state.clone())
                .oneshot(builder.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "accepted origin {origin:?} for host {host}"
            );
        }

        // Browsers attach Origin to this management POST, so the same-origin local UI can read
        // the privacy-sensitive address set without an operator token.
        let response = router(state)
            .oneshot(local_json_request("/api/wallet/addresses", "{}".to_owned()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn public_stats_are_readable_from_any_origin() {
        let directory = tempfile::tempdir().unwrap();
        let state = management_state(
            &directory,
            Arc::new(Wallet::from_seed([3; 32])),
            "unused-token-value-32-bytes-long",
        );
        let get = |uri: &str| {
            Request::get(uri)
                .header(header::ORIGIN, "https://stats.example")
                .body(Body::empty())
                .unwrap()
        };

        let response = public_wallet_router(state.clone())
            .oneshot(get("/api/public/stats?window=week"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let stats: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(stats["network"], chain_params().id);
        assert_eq!(stats["network_name"], chain_params().name);
        assert_eq!(stats["window"], "week");
        assert_eq!(stats["holders"], 1);
        assert_eq!(
            stats["balances"][0]["address"],
            hex(&address_from_public_key(&GENESIS_MINER))
        );
        assert_eq!(stats["balances"][0]["amount"], GENESIS_REWARD);
        assert_eq!(stats["mining"]["heartbeats"], 0);
        assert!(stats["tickets"].as_array().unwrap().is_empty());

        let invalid = public_wallet_router(state.clone())
            .oneshot(get("/api/public/stats?window=year"))
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

        // The wallet routes keep their own origin allowlist.
        let wallet = public_wallet_router(state)
            .oneshot(get(&format!("/api/public/wallet/{}", hex(&[1; 32]))))
            .await
            .unwrap();
        assert_eq!(wallet.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn public_wallet_api_views_utxos_and_accepts_signed_transactions() {
        use crate::consensus::{
            Condition, GENESIS_REWARD, Input, KeyRef, OutPoint, Output, PROTOCOL_VERSION, Witness,
        };

        const GENESIS_SEED: [u8; 32] = [
            0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec,
            0x2c, 0xc4, 0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03,
            0x1c, 0xae, 0x7f, 0x60,
        ];
        let directory = tempfile::tempdir().unwrap();
        let wallet = Arc::new(Wallet::from_seed(GENESIS_SEED));
        let state = management_state(
            &directory,
            Arc::clone(&wallet),
            "unused-token-value-32-bytes-long",
        );
        let build = |fee| {
            let state = state.clone();
            let wallet = Arc::clone(&wallet);
            async move {
                let node = state.node.lock().await;
                wallet
                    .build_transaction(
                        node.chain().tip(),
                        &node.reserved_inputs(),
                        [7; 32],
                        1_000_000,
                        fee,
                    )
                    .unwrap()
            }
        };
        let unavailable = router(state.clone())
            .oneshot(
                Request::get(format!("/api/public/wallet/{}", hex(&wallet.address())))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unavailable.status(), StatusCode::NOT_FOUND);

        let unavailable = public_wallet_router(state.clone())
            .oneshot(Request::get("/api/status").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(unavailable.status(), StatusCode::NOT_FOUND);

        // Free transactions are below the relay minimum and never reach the mempool.
        let free = build(0).await;
        let request = Request::post("/api/public/transactions")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "https://wallet.getiuna.org")
            .body(Body::from(serde_json::to_vec(&free).unwrap()))
            .unwrap();
        let response = public_wallet_router(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // A fragmented but consensus-sized transaction is larger in JSON than the previous
        // 64-KiB HTTP cap. It must reach validation rather than fail in Axum's body extractor.
        let fragmented = Transaction {
            version: PROTOCOL_VERSION,
            inputs: (0_u32..150)
                .map(|index| Input {
                    previous_output: OutPoint {
                        transaction_id: [u8::try_from(index % 251).unwrap(); 32],
                        output_index: index,
                    },
                    condition: Condition::Key(KeyRef::ed25519([255; 32])),
                    witness: Witness::Key {
                        signature: vec![255; 64],
                    },
                })
                .collect(),
            outputs: vec![Output {
                owner: [7; 32],
                value: 1,
            }],
        };
        let body = serde_json::to_vec(&fragmented).unwrap();
        assert!(body.len() > 64 * 1024);
        assert!(body.len() < MAX_PUBLIC_TRANSACTION_JSON_BYTES);
        let request = Request::post("/api/public/transactions")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "https://wallet.getiuna.org")
            .body(Body::from(body))
            .unwrap();
        let response = public_wallet_router(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let transaction = build(1).await;
        let request = Request::post("/api/public/transactions")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "https://wallet.getiuna.org")
            .body(Body::from(serde_json::to_vec(&transaction).unwrap()))
            .unwrap();
        let response = public_wallet_router(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "https://wallet.getiuna.org"
        );

        let request = Request::get(format!("/api/public/wallet/{}", hex(&wallet.address())))
            .body(Body::empty())
            .unwrap();
        let response = public_wallet_router(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        let view: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(view["pending_transaction_ids"][0], hex(&transaction.id()));

        let addresses = |addresses: Vec<String>| {
            Request::post("/api/public/wallet-addresses")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ORIGIN, "https://wallet.getiuna.org")
                .body(Body::from(
                    serde_json::to_vec(&serde_json::json!({ "addresses": addresses })).unwrap(),
                ))
                .unwrap()
        };
        let response = public_wallet_router(state.clone())
            .oneshot(addresses(vec![
                hex(&wallet.address()),
                hex(&transaction.outputs[1].owner),
                hex(&wallet.receive_address(0)),
            ]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let batch: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        let summaries = batch["addresses"].as_array().unwrap();
        assert_eq!(summaries[0]["address"], hex(&wallet.address()));
        assert_eq!(summaries[0]["balance"], GENESIS_REWARD);
        assert_eq!(summaries[0]["spendable_balance"], 0);
        assert_eq!(summaries[0]["utxo_count"], 1);
        // The pending change address already counts as used, so a second send moves on.
        assert_eq!(summaries[1]["used"], true);
        assert_eq!(summaries[1]["utxo_count"], 0);
        assert_eq!(summaries[2]["used"], false);
        assert_eq!(batch["pending_transaction_ids"][0], hex(&transaction.id()));
        assert_eq!(batch["tip_hash"], view["tip_hash"]);
        assert_eq!(batch["tip_timestamp"], view["tip_timestamp"]);

        let activity_request = Request::post("/api/public/wallet-activity")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "https://wallet.getiuna.org")
            .body(Body::from(
                serde_json::to_vec(&serde_json::json!({
                    "addresses": [hex(&wallet.address()), hex(&transaction.outputs[1].owner)],
                    "public_key": hex(&wallet.public_key())
                }))
                .unwrap(),
            ))
            .unwrap();
        let response = public_wallet_router(state.clone())
            .oneshot(activity_request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let activity: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(activity["pending"][0]["kind"], "sent");
        // The amount for the recipient plus one unit of fee; change remains ours.
        assert_eq!(activity["pending"][0]["amount"], 1_000_001);
        assert_eq!(activity["tip_timestamp"], view["tip_timestamp"]);
        assert_eq!(activity["next_before_height"], serde_json::Value::Null);

        // A browser wallet can discover the root and every key in both bounded derivation
        // branches. Activity must accept that complete set instead of failing once it grows past
        // the smaller summary-batch limit.
        let activity_request = Request::post("/api/public/wallet-activity")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "https://wallet.getiuna.org")
            .body(Body::from(
                serde_json::to_vec(&serde_json::json!({
                    "addresses": vec![hex(&wallet.address()); MAX_PUBLIC_WALLET_ACTIVITY_ADDRESSES],
                    "public_key": hex(&wallet.public_key())
                }))
                .unwrap(),
            ))
            .unwrap();
        let response = public_wallet_router(state.clone())
            .oneshot(activity_request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        for rejected in [
            Vec::new(),
            vec![hex(&wallet.address()); MAX_PUBLIC_WALLET_ADDRESSES + 1],
            vec!["not-an-address".to_owned()],
        ] {
            let response = public_wallet_router(state.clone())
                .oneshot(addresses(rejected))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }

        let request = Request::builder()
            .method(Method::OPTIONS)
            .uri("/api/public/transactions")
            .header(header::ORIGIN, "https://wallet.getiuna.org")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "content-type")
            .body(Body::empty())
            .unwrap();
        let response = public_wallet_router(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_METHODS)
                .unwrap(),
            "GET, POST, OPTIONS"
        );

        let request = Request::get(format!("/api/public/wallet/{}", hex(&wallet.address())))
            .header(header::ORIGIN, "https://wallet.getiuna.org")
            .body(Body::empty())
            .unwrap();
        let response = public_wallet_router(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let view: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(view["address"], hex(&wallet.address()));
        assert_eq!(view["used"], true);
        assert_eq!(view["balance"], GENESIS_REWARD);
        assert_eq!(view["spendable_balance"], 0);
        assert_eq!(view["utxos"][0]["reserved"], true);
        assert_eq!(view["utxos_truncated"], false);
        assert_eq!(view["next_utxo_offset"], serde_json::Value::Null);

        let request = Request::get(format!("/api/public/wallet/{}", hex(&wallet.address())))
            .header(header::ORIGIN, "https://malicious.example")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            public_wallet_router(state)
                .oneshot(request)
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn authenticated_management_routes_submit_and_reserve_wallet_objects() {
        use crate::consensus::{GENESIS_REWARD, INITIAL_LEDGER_SUBSIDY, minimum_ticket_budget};

        const TOKEN: &str = "0123456789abcdef0123456789abcdef";
        const GENESIS_SEED: [u8; 32] = [
            0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec,
            0x2c, 0xc4, 0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03,
            0x1c, 0xae, 0x7f, 0x60,
        ];

        let transaction_directory = tempfile::tempdir().unwrap();
        let wallet = Arc::new(Wallet::from_seed(GENESIS_SEED));
        let transaction_state =
            management_state(&transaction_directory, Arc::clone(&wallet), TOKEN);
        let response = router(transaction_state.clone())
            .oneshot(json_request(
                "/api/ledger-transactions",
                serde_json::json!({
                    "recipient": hex(&[92; 32]),
                    "amount": 10_000_000,
                    "fee": 7
                })
                .to_string(),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            transaction_state
                .node
                .lock()
                .await
                .pending_transaction_count(),
            1
        );
        assert_eq!(
            transaction_state.node.lock().await.reserved_inputs().len(),
            1
        );
        let response = router(transaction_state.clone())
            .oneshot(Request::get("/api/mempool").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let mempool: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(mempool["ledger_transactions"].as_array().unwrap().len(), 1);
        assert_eq!(
            mempool["ledger_transactions"][0]["version"],
            PROTOCOL_VERSION
        );
        let detail = mempool_detail(
            &transaction_state,
            mempool["ledger_transactions"][0]["id"].as_str().unwrap(),
        )
        .await;
        assert_eq!(mempool["ledger_transactions"][0]["input_count"], 1);
        assert_balanced(&detail);
        assert_eq!(
            mempool["ledger_transactions"][0]["fee_split"],
            detail["fee_split"]
        );
        assert_eq!(
            detail["inputs"][0]["signature"].as_str().unwrap().len(),
            128
        );
        assert_eq!(detail["inputs"][0]["value"], GENESIS_REWARD);
        assert!(mempool["mining_tickets"].as_array().unwrap().is_empty());

        let response = router(transaction_state.clone())
            .oneshot(json_request(
                "/api/wallet/addresses",
                "{}".to_owned(),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let addresses: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let addresses = addresses["addresses"].as_array().unwrap();
        assert_eq!(addresses.len(), 1 + 2 * WALLET_ADDRESS_SCAN_LIMIT as usize);
        assert_eq!(addresses[0]["kind"], "mining");
        assert_eq!(addresses[0]["address"], hex(&wallet.address()));
        assert_eq!(addresses[1]["kind"], "receive");
        assert_eq!(addresses[1]["index"], 0);
        assert_eq!(addresses[1]["current"], true);
        assert_eq!(
            addresses[1 + WALLET_ADDRESS_SCAN_LIMIT as usize]["kind"],
            "change"
        );
        assert_eq!(
            addresses[1 + WALLET_ADDRESS_SCAN_LIMIT as usize]["used"],
            true
        );

        let response = router(transaction_state.clone())
            .oneshot(Request::get("/api/status").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let status: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status["wallet_balance"], GENESIS_REWARD);
        assert_eq!(status["wallet_spendable_balance"], 0);
        assert_eq!(status["wallet_utxos"], 1);
        assert_eq!(status["wallet_spendable_utxos"], 0);
        assert_eq!(status["wallet_transfer_limit"]["inputs"], 0);
        assert_eq!(status["wallet_transfer_limit"]["value"], 0);
        assert_eq!(status["wallet_public_key"], hex(&wallet.public_key()));
        assert_eq!(status["wallet_exists"], true);

        let response = router(transaction_state.clone())
            .oneshot(
                Request::get("/api/wallet/utxos?limit=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let utxos: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(utxos["public_key"], hex(&wallet.public_key()));
        assert_eq!(utxos["total"], 1);
        assert_eq!(utxos["utxos"][0]["value"], GENESIS_REWARD);
        assert_eq!(utxos["utxos"][0]["reserved"], true);
        assert_eq!(utxos["next_offset"], serde_json::Value::Null);

        // Once locked, the same funded wallet reveals neither its keys, funds nor history.
        transaction_state.wallet.write().unwrap().unlocked = None;
        let response = router(transaction_state.clone())
            .oneshot(Request::get("/api/status").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let status: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status["wallet_exists"], true);
        assert_eq!(status["wallet_unlocked"], false);
        for field in [
            "wallet_public_key",
            "wallet_receive_address",
            "wallet_balance",
            "wallet_spendable_balance",
            "wallet_utxos",
            "wallet_spendable_utxos",
            "wallet_transfer_limit",
            "ledger_ticket_power",
        ] {
            assert_eq!(status[field], serde_json::Value::Null, "{field}");
        }
        for path in ["/api/wallet/activity", "/api/wallet/utxos"] {
            let response = router(transaction_state.clone())
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::LOCKED, "{path}");
        }

        let ticket_directory = tempfile::tempdir().unwrap();
        let ticket_state = management_state(&ticket_directory, wallet, TOKEN);
        let response = router(ticket_state.clone())
            .oneshot(json_request(
                "/api/mining-tickets",
                serde_json::json!({
                    "budget": minimum_ticket_budget(1, INITIAL_LEDGER_SUBSIDY).unwrap(),
                    "duration": 1,
                    "fee": 3
                })
                .to_string(),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(ticket_state.node.lock().await.pending_ticket_count(), 1);
        assert_eq!(ticket_state.node.lock().await.reserved_inputs().len(), 1);
        let response = router(ticket_state.clone())
            .oneshot(Request::get("/api/mempool").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let mempool: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(mempool["mining_tickets"][0]["fee"], 3);
        assert_eq!(
            mempool["mining_tickets"][0]["lifecycle_heartbeats"],
            mempool["mining_tickets"][0]["duration"].as_u64().unwrap() + 9
        );
        assert_eq!(mempool["mining_tickets"][0]["version"], PROTOCOL_VERSION);
        let detail = mempool_detail(
            &ticket_state,
            mempool["mining_tickets"][0]["id"].as_str().unwrap(),
        )
        .await;
        assert_balanced(&detail);
        assert_eq!(detail["lottery_seed"].as_str().unwrap().len(), 64);
        assert_eq!(detail["inputs"].as_array().unwrap().len(), 1);
        assert_eq!(
            detail["inputs"][0]["signature"].as_str().unwrap().len(),
            128
        );
        assert!(detail.get("change").is_some());
        assert!(
            mempool["ledger_transactions"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        let response = router(ticket_state.clone())
            .oneshot(authenticated_post("/api/hash-mining/heartbeat", TOKEN))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let mined: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(mined["height"], 1);
        assert_eq!(mined["hash"].as_str().unwrap().len(), 64);
        assert_eq!(ticket_state.node.lock().await.status().height, 1);
        assert_eq!(ticket_state.node.lock().await.pending_ticket_count(), 0);
    }

    #[tokio::test]
    async fn resumed_mining_bootstraps_the_first_ticket_exactly_once() {
        // The miner loop calls this on every iteration, including after a restart that resumed
        // mining from a saved preference without going through the HTTP toggle.
        let directory = tempfile::tempdir().unwrap();
        let state = management_state(
            &directory,
            Arc::new(Wallet::from_seed([42; 32])),
            "0123456789abcdef0123456789abcdef",
        );
        let mut node = state.node.lock().await;
        let ticket = submit_bootstrap_ticket(&mut node, [42; 32])
            .unwrap()
            .unwrap();
        assert_eq!(ticket.mining_public_key, [42; 32]);
        assert_eq!(node.pending_ticket_count(), 1);
        assert!(
            submit_bootstrap_ticket(&mut node, [43; 32])
                .unwrap()
                .is_none()
        );
        assert_eq!(node.pending_ticket_count(), 1);
    }

    #[tokio::test]
    async fn enabling_first_miner_bootstraps_expenditure_and_pays_its_inclusion_fee() {
        const TOKEN: &str = "0123456789abcdef0123456789abcdef";
        let directory = tempfile::tempdir().unwrap();
        let wallet = Arc::new(Wallet::from_seed([42; 32]));
        let state = management_state(&directory, wallet, TOKEN);
        let worker_count = max_mining_workers().min(4);

        let response = router(state.clone())
            .oneshot(json_request(
                "/api/hash-mining",
                serde_json::json!({ "enabled": true, "workers": 0 }).to_string(),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let response = router(state.clone())
            .oneshot(json_request(
                "/api/hash-mining",
                serde_json::json!({ "enabled": true, "workers": worker_count }).to_string(),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let enabled: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(enabled["bootstrap_ticket_submitted"], true);
        assert_eq!(enabled["workers"], worker_count);
        assert_eq!(
            state.heartbeat_mining_workers.load(Ordering::Relaxed),
            worker_count
        );
        assert_eq!(state.node.lock().await.pending_ticket_count(), 1);

        let response = router(state.clone())
            .oneshot(authenticated_post("/api/hash-mining/heartbeat", TOKEN))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let mined: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let response = router(state.clone())
            .oneshot(
                Request::get(format!("/api/blocks/{}", mined["hash"].as_str().unwrap()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let detail: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(detail["tickets"].as_array().unwrap().len(), 1);
        assert_eq!(detail["tickets"][0]["budget"], GENESIS_REWARD - 1_000_000);
        assert_eq!(detail["tickets"][0]["version"], PROTOCOL_VERSION);
        assert_eq!(detail["tickets"][0]["fee"], 1_000_000);
        assert_balanced(&detail["tickets"][0]);
        assert_eq!(
            detail["tickets"][0]["inputs"][0]["signature"]
                .as_str()
                .unwrap()
                .len(),
            128
        );

        let response = router(state.clone())
            .oneshot(json_request(
                "/api/ledger-mining",
                serde_json::json!({ "enabled": true }).to_string(),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(state.ledger_mining.load(Ordering::Relaxed));

        let response = router(state)
            .oneshot(Request::get("/api/status").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let status: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(status["wallet_balance"].as_u64().unwrap() >= 1_000_000);
        assert_eq!(status["heartbeat_mining_enabled"], true);
        assert_eq!(status["heartbeat_mining_workers"], worker_count);
        assert_eq!(status["heartbeat_mining_max_workers"], max_mining_workers());
        assert_eq!(status["ledger_mining_enabled"], true);
    }

    /// What the transaction modal shows: everything on the right must equal the inputs.
    fn assert_balanced(view: &serde_json::Value) {
        let value = |field: &serde_json::Value| field.as_u64().unwrap();
        let inputs = view["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|input| value(&input["value"]))
            .sum::<u64>();
        let outputs = view["outputs"].as_array().map_or(0, |outputs| {
            outputs.iter().map(|output| value(&output["value"])).sum()
        });
        let fees = if view["fee_split"].is_null() {
            value(&view["fee"])
        } else {
            let split = &view["fee_split"];
            value(&split["heartbeat_miner"]["value"]) + value(&split["ledger_winner"]["value"])
        };
        let locked = view["budget"].as_u64().unwrap_or(0);
        let change = view["change"]["value"].as_u64().unwrap_or(0);
        assert!(inputs > 0);
        assert_eq!(inputs, outputs + locked + change + fees, "{view}");
    }

    async fn mempool_detail(state: &ConsensusHttpState, id: &str) -> serde_json::Value {
        let response = router(state.clone())
            .oneshot(
                Request::get(format!("/api/mempool/{id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn loopback_hosts_are_recognized_with_and_without_a_port() {
        for host in [
            "127.0.0.1",
            "127.0.0.1:8080",
            "localhost:8080",
            "[::1]:8080",
            "[::1]",
            "127.0.0.2:8080",
            "LOCALHOST",
        ] {
            assert!(is_loopback_host(host), "{host}");
        }
        for host in [
            "evil.example",
            "evil.example:8080",
            "127.0.0.1.evil.example:80",
            "192.168.1.5:8080",
            "[::ffff:192.168.1.5]",
            "",
        ] {
            assert!(!is_loopback_host(host), "{host}");
        }
    }

    #[test]
    fn local_management_origins_must_be_the_loopback_page_itself() {
        for (origin, host) in [
            ("http://127.0.0.1:8080", "127.0.0.1:8080"),
            ("http://127.0.0.1", "127.0.0.1"),
            ("http://localhost:8080", "LOCALHOST:8080"),
            ("http://[::1]:8080", "[::1]:8080"),
            ("http://127.0.0.2:8080", "127.0.0.2:8080"),
        ] {
            assert!(is_same_local_origin(origin, host), "{origin} {host}");
        }
        for (origin, host) in [
            ("http://127.0.0.1:9000", "127.0.0.1:8080"),
            ("https://127.0.0.1:8080", "127.0.0.1:8080"),
            ("http://evil.example:8080", "evil.example:8080"),
            ("http://192.168.1.5:8080", "192.168.1.5:8080"),
            ("null", "127.0.0.1:8080"),
        ] {
            assert!(!is_same_local_origin(origin, host), "{origin} {host}");
        }
    }

    #[tokio::test]
    async fn public_listeners_answer_addresses_and_named_hosts_only() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = management_state(
            &directory,
            Arc::new(Wallet::from_seed([42; 32])),
            "0123456789abcdef0123456789abcdef",
        );
        state.operator_token_hash = None;
        let application = operator_router(
            state,
            "0.0.0.0:8080".parse().unwrap(),
            &["Admin.Example".to_owned()],
        );
        let status = |host: &'static str| {
            let application = application.clone();
            async move {
                application
                    .oneshot(
                        Request::get("/api/status")
                            .header(header::HOST, host)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap()
                    .status()
            }
        };

        for host in [
            "192.168.1.5:8080",
            "[2001:db8::1]:8080",
            "localhost:8080",
            "admin.example",
        ] {
            assert_eq!(status(host).await, StatusCode::OK, "{host}");
        }
        for host in [
            "evil.example:8080",
            "admin.example.evil.example",
            "192.168.1.5.evil.example",
        ] {
            assert_eq!(status(host).await, StatusCode::FORBIDDEN, "{host}");
        }
    }

    #[tokio::test]
    async fn loopback_listeners_reject_rebound_hosts_on_reads() {
        let application = Router::new()
            .route("/api/status", get(|| async { "ok" }))
            .layer(middleware::from_fn(require_loopback_host));
        let request = |host: &str| {
            Request::get("/api/status")
                .header(header::HOST, host)
                .body(Body::empty())
                .unwrap()
        };
        let allowed = application
            .clone()
            .oneshot(request("127.0.0.1:8080"))
            .await
            .unwrap();
        assert_eq!(allowed.status(), StatusCode::OK);
        let rejected = application
            .oneshot(request("evil.example:8080"))
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn tokenless_management_on_a_container_listener_rejects_rebound_hosts() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = management_state(
            &directory,
            Arc::new(Wallet::from_seed([42; 32])),
            "0123456789abcdef0123456789abcdef",
        );
        state.operator_token_hash = None;
        state.trusted_management = true;
        let application = operator_router(state, "0.0.0.0:8080".parse().unwrap(), &[]);
        let request = |host: &str| {
            Request::get("/api/status")
                .header(header::HOST, host)
                .body(Body::empty())
                .unwrap()
        };

        let published = application
            .clone()
            .oneshot(request("127.0.0.1:8081"))
            .await
            .unwrap();
        assert_eq!(published.status(), StatusCode::OK);
        let rebound = application
            .oneshot(request("evil.example:8081"))
            .await
            .unwrap();
        assert_eq!(rebound.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn block_fee_shares_sum_to_the_split_of_the_block_total() {
        let fees = [1_u64, 1, 3, 4, 7];
        let total = fees.iter().sum::<u64>();
        let mut fees_before = 0;
        let (mut heartbeat, mut winner) = (0, 0);
        for fee in fees {
            let split = block_fee_split(fees_before, fee, [1; 32], Some([2; 32]));
            assert_eq!(split.heartbeat_miner.value + split.ledger_winner.value, fee);
            assert!(
                split
                    .heartbeat_miner
                    .value
                    .abs_diff(split.ledger_winner.value)
                    <= 1
            );
            heartbeat += split.heartbeat_miner.value;
            winner += split.ledger_winner.value;
            fees_before += fee;
        }
        assert_eq!((heartbeat, winner), split_transaction_fees(total));
    }

    #[test]
    fn projected_block_details_match_the_view_built_from_chain_state() {
        let directory = tempfile::tempdir().unwrap();
        let store = ConsensusUiStore::open(directory.path().join("ui.sqlite3")).unwrap();
        let mut chain = crate::consensus::Chain::from_genesis().unwrap();
        let timestamp = chain.tip().tip_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        let (block, _) =
            crate::consensus::mine_child(chain.tip(), timestamp, [42; 32], Vec::new(), None)
                .unwrap();
        let parent = chain.tip().clone();
        chain.submit(block.clone(), timestamp).unwrap();
        store.project(&chain).unwrap();

        let stored: serde_json::Value =
            serde_json::from_str(&store.block_detail(&hex(&block.hash())).unwrap().unwrap())
                .unwrap();

        let built = block_detail_view(&block, Some(&parent)).unwrap();
        assert_eq!(stored, serde_json::to_value(built).unwrap());
        assert_eq!(store.block_detail(&hex(&[9; 32])).unwrap(), None);
    }

    async fn call(
        state: &ConsensusHttpState,
        request: Request<Body>,
    ) -> (StatusCode, serde_json::Value) {
        let response = router(state.clone()).oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    /// Mines Heartbeats with Ledger blocks won by `wallet` until `done` holds for the node.
    async fn mine_until(
        state: &ConsensusHttpState,
        wallet: &Wallet,
        mut done: impl FnMut(&Node<ConsensusChainStore>) -> bool,
    ) {
        for attempt in 0_u64..400 {
            let mut node = state.node.lock().await;
            if done(&node) {
                return;
            }
            if node.status().tracked_tickets == 0 && node.pending_ticket_count() == 0 {
                let tip = node.chain().tip();
                let budget = minimum_ticket_budget(
                    LEDGER_TARGET_INTERVAL_HEARTBEATS,
                    subsidy(tip.ledger_blocks, tip.minted).unwrap(),
                )
                .unwrap();
                wallet
                    .submit_ticket(
                        &mut node,
                        TicketParameters {
                            budget,
                            duration: LEDGER_TARGET_INTERVAL_HEARTBEATS,
                            fee: 1,
                            mining_public_key: wallet.public_key(),
                            lottery_seed: tagged_hash(
                                b"IUNA-HTTP-HTLC-TEST-v1",
                                &attempt.to_be_bytes(),
                            ),
                        },
                    )
                    .unwrap();
            }
            let timestamp = node
                .chain()
                .tip()
                .tip_timestamp
                .saturating_add(HEARTBEAT_TARGET_INTERVAL_SECS);
            for draft in node.candidate_drafts(wallet.public_key()).unwrap() {
                let candidate = wallet.sign_candidate(draft).unwrap();
                node.submit_candidate(candidate).unwrap();
            }
            node.mine_next(timestamp, wallet.public_key()).unwrap();
        }
        panic!("the chain did not reach the expected state");
    }

    #[tokio::test]
    async fn htlcs_are_locked_claimed_and_refunded_through_the_api() {
        use crate::app::wallet_commands::MIN_HTLC_TIMEOUT_HEARTBEATS;
        const TOKEN: &str = "0123456789abcdef0123456789abcdef";
        let directory = tempfile::tempdir().unwrap();
        let wallet = Arc::new(Wallet::from_seed([43; 32]));
        let state = management_state(&directory, Arc::clone(&wallet), TOKEN);
        let post = |path: &str, body: serde_json::Value| {
            call(&state, json_request(path, body.to_string(), Some(TOKEN)))
        };
        let status_of = |id: &str, from_height: u64| {
            let path = format!("/api/htlc/{id}/0?from_height={from_height}");
            call(&state, Request::get(path).body(Body::empty()).unwrap())
        };
        let (status, _) = post("/api/hash-mining", serde_json::json!({ "enabled": true })).await;
        assert_eq!(status, StatusCode::OK);
        let preimage = [61; 32];
        let payment_hash = hex(&Sha256::digest(preimage));
        let (status, key) = post(
            "/api/wallet/swap-key",
            serde_json::json!({ "payment_hash": payment_hash }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let hash_bytes = decode_hex_32(&payment_hash, "hash").unwrap();
        let own_key = hex(&wallet.swap_key(&hash_bytes).public_key);
        assert_eq!(key["public_key"], own_key);
        // The counterparty claims with its own wallet's swap key for the same hash.
        let counterparty = Wallet::from_seed([44; 32]);
        let recipient = hex(&counterparty.swap_key(&hash_bytes).public_key);
        let lock_to = |recipient: &str, timeout_height: u64| {
            post(
                "/api/wallet/htlc",
                serde_json::json!({
                    "payment_hash": payment_hash,
                    "recipient": recipient,
                    "timeout_height": timeout_height,
                    "amount": 1_000_000,
                    "fee": 100,
                }),
            )
        };
        let lock = |timeout_height: u64| lock_to(&recipient, timeout_height);

        // Before activation an HTLC could not be spent, so the wallet refuses to lock one.
        let (status, refused) = lock(1_000).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");

        let ready = chain_params().transaction_v4_height + crate::consensus::WINNER_WINDOW;
        mine_until(&state, &wallet, |node| {
            let tip = node.chain().tip();
            tip.height >= ready && wallet.balance(tip) >= 3_000_000
        })
        .await;
        let tip_height = |node: &Node<ConsensusChainStore>| node.chain().tip().height;
        let locked_at = tip_height(&*state.node.lock().await);

        // Locks nobody could claim, or whose timeout is out of range, are refused.
        let not_a_point = (0_u8..=255)
            .map(|byte| [byte; 32])
            .find(|key| ed25519_dalek::VerifyingKey::from_bytes(key).is_err())
            .unwrap();
        for (recipient, timeout) in [
            (own_key.clone(), locked_at + 1_000),
            (hex(&not_a_point), locked_at + 1_000),
            (
                recipient.clone(),
                locked_at + MIN_HTLC_TIMEOUT_HEARTBEATS - 1,
            ),
            (
                recipient.clone(),
                locked_at + MAX_HTLC_TIMEOUT_HEARTBEATS + 1,
            ),
        ] {
            let (status, refused) = lock_to(&recipient, timeout).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        }

        // Claim: lock, wait for the HTLC, claim with the preimage, then read it back.
        let (status, locked) = lock(locked_at + 1_000).await;
        assert_eq!(status, StatusCode::OK, "{locked}");
        assert_eq!(locked["output_index"], 0);
        assert_eq!(locked["condition"]["recipient"], recipient);
        let lock_id = locked["id"].as_str().unwrap().to_owned();
        let point = OutPoint {
            transaction_id: decode_hex_32(&lock_id, "id").unwrap(),
            output_index: 0,
        };
        // While the lock waits in the mempool, the status already shows the output it creates.
        let (_, lock_pending) = status_of(&lock_id, locked_at).await;
        assert_eq!(lock_pending["status"], "lock_pending");
        assert_eq!(lock_pending["value"], 1_000_000);
        assert_eq!(lock_pending["owner"], locked["address"]);
        let (status, missing) = call(
            &state,
            Request::get(format!("/api/htlc/{}/0", hex(&[9; 32])))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(missing["status"], "not_found");
        mine_until(&state, &wallet, |node| {
            node.chain().tip().utxos.contains_key(&point)
        })
        .await;
        let (_, unspent) = status_of(&lock_id, locked_at).await;
        assert_eq!(unspent["status"], "unspent");
        assert_eq!(unspent["value"], 1_000_000);
        assert_eq!(unspent["owner"], locked["address"]);

        let claim = |preimage: [u8; 32]| {
            post(
                "/api/wallet/htlc/claim",
                serde_json::json!({
                    "transaction_id": lock_id,
                    "output_index": 0,
                    "condition": locked["condition"],
                    "preimage": hex(&preimage),
                    "fee": 100,
                }),
            )
        };
        // This wallet funded the HTLC; only the counterparty holds the recipient key.
        for preimage in [[0; 32], preimage] {
            let (status, refused) = claim(preimage).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        }
        let condition = serde_json::from_value::<HtlcConditionJson>(locked["condition"].clone())
            .unwrap()
            .to_condition()
            .unwrap();
        let claim_id = counterparty
            .submit_htlc_spend(
                &mut *state.node.lock().await,
                point.clone(),
                &condition,
                HtlcSpend::Claim { preimage },
                100,
            )
            .unwrap()
            .id;
        let (_, pending) = status_of(&lock_id, locked_at).await;
        assert_eq!(pending["status"], "pending");
        assert_eq!(pending["branch"], "claim");
        assert_eq!(pending["preimage"], hex(&preimage));
        let item_path = format!("/api/mempool/{}", hex(&claim_id));
        let (_, item) = call(&state, Request::get(item_path).body(Body::empty()).unwrap()).await;
        let input = &item["inputs"][0];
        assert_eq!(input["owner"], locked["address"]);
        assert_eq!(input["public_key"], recipient);
        assert_eq!(input["htlc_branch"], "claim");
        assert_eq!(input["preimage"], hex(&preimage));
        mine_until(&state, &wallet, |node| {
            !node.has_pending_transaction(&claim_id)
                && !node.chain().tip().utxos.contains_key(&point)
        })
        .await;
        let (_, spent) = status_of(&lock_id, locked_at).await;
        assert_eq!(spent["status"], "spent");
        assert_eq!(spent["transaction_id"], hex(&claim_id));
        assert_eq!(spent["branch"], "claim");
        assert_eq!(spent["preimage"], hex(&preimage));
        // An HTLC older than the block search still reads as unspent or pending; only an old
        // spend is out of reach.
        assert_eq!(status_of(&lock_id, 0).await.1["status"], "spent");

        // Refund: refuse an early refund, refund once the timeout passed.
        let locked_at = tip_height(&*state.node.lock().await);
        let timeout = locked_at + 2 * MIN_HTLC_TIMEOUT_HEARTBEATS;
        let (status, locked) = lock(timeout).await;
        assert_eq!(status, StatusCode::OK, "{locked}");
        let lock_id = locked["id"].as_str().unwrap().to_owned();
        let point = OutPoint {
            transaction_id: decode_hex_32(&lock_id, "id").unwrap(),
            output_index: 0,
        };
        let refund = || {
            post(
                "/api/wallet/htlc/refund",
                serde_json::json!({
                    "transaction_id": lock_id,
                    "output_index": 0,
                    "condition": locked["condition"],
                    "fee": 100,
                }),
            )
        };
        mine_until(&state, &wallet, |node| {
            node.chain().tip().utxos.contains_key(&point)
        })
        .await;
        assert!(tip_height(&*state.node.lock().await) < timeout);
        let (status, early) = refund().await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{early}");
        mine_until(&state, &wallet, |node| tip_height(node) >= timeout).await;
        let (status, refunded) = refund().await;
        assert_eq!(status, StatusCode::OK, "{refunded}");
        let refund_id = decode_hex_32(refunded["id"].as_str().unwrap(), "id").unwrap();
        mine_until(&state, &wallet, |node| {
            !node.has_pending_transaction(&refund_id)
                && !node.chain().tip().utxos.contains_key(&point)
        })
        .await;
        let (_, spent) = status_of(&lock_id, locked_at).await;
        assert_eq!(spent["status"], "spent");
        assert_eq!(spent["branch"], "refund");
        assert_eq!(spent["preimage"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn block_details_expose_transactions_from_a_ledger_sidecar() {
        const TOKEN: &str = "0123456789abcdef0123456789abcdef";
        let directory = tempfile::tempdir().unwrap();
        let wallet = Arc::new(Wallet::from_seed([42; 32]));
        let state = management_state(&directory, Arc::clone(&wallet), TOKEN);

        let response = router(state.clone())
            .oneshot(json_request(
                "/api/hash-mining",
                serde_json::json!({ "enabled": true }).to_string(),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        {
            let mut node = state.node.lock().await;
            let timestamp = node
                .chain()
                .tip()
                .tip_timestamp
                .saturating_add(HEARTBEAT_TARGET_INTERVAL_SECS);
            for draft in node.candidate_drafts(wallet.public_key()).unwrap() {
                let candidate = wallet.sign_candidate(draft).unwrap();
                node.submit_candidate(candidate).unwrap();
            }
            node.mine_next(timestamp, wallet.public_key()).unwrap();
        }

        let response = router(state.clone())
            .oneshot(json_request(
                "/api/ledger-transactions",
                serde_json::json!({
                    "recipient": hex(&[77; 32]),
                    "amount": 1_000_000,
                    "fee": 100,
                })
                .to_string(),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        for attempt in 0_u64..200 {
            let mut node = state.node.lock().await;
            if node.status().tracked_tickets == 0 && node.pending_ticket_count() == 0 {
                let tip = node.chain().tip();
                let budget = minimum_ticket_budget(
                    LEDGER_TARGET_INTERVAL_HEARTBEATS,
                    subsidy(tip.ledger_blocks, tip.minted).unwrap(),
                )
                .unwrap();
                wallet
                    .submit_ticket(
                        &mut node,
                        TicketParameters {
                            budget,
                            duration: LEDGER_TARGET_INTERVAL_HEARTBEATS,
                            fee: 1,
                            mining_public_key: wallet.public_key(),
                            lottery_seed: tagged_hash(
                                b"IUNA-HTTP-BLOCK-DETAIL-TEST-v1",
                                &attempt.to_be_bytes(),
                            ),
                        },
                    )
                    .unwrap();
            }
            let timestamp = node
                .chain()
                .tip()
                .tip_timestamp
                .saturating_add(HEARTBEAT_TARGET_INTERVAL_SECS);
            for draft in node.candidate_drafts(wallet.public_key()).unwrap() {
                let candidate = wallet.sign_candidate(draft).unwrap();
                node.submit_candidate(candidate).unwrap();
            }
            node.mine_next(timestamp, wallet.public_key()).unwrap();
            if node.pending_transaction_count() == 0 {
                break;
            }
        }
        // The bootstrap ticket is signed by the genesis key, so buy one with this wallet.
        {
            let mut node = state.node.lock().await;
            let tip = node.chain().tip();
            let budget = minimum_ticket_budget(
                LEDGER_TARGET_INTERVAL_HEARTBEATS,
                subsidy(tip.ledger_blocks, tip.minted).unwrap(),
            )
            .unwrap();
            let timestamp = tip
                .tip_timestamp
                .saturating_add(HEARTBEAT_TARGET_INTERVAL_SECS);
            wallet
                .submit_ticket(
                    &mut node,
                    TicketParameters {
                        budget,
                        duration: LEDGER_TARGET_INTERVAL_HEARTBEATS,
                        fee: 1,
                        mining_public_key: wallet.public_key(),
                        lottery_seed: [9; 32],
                    },
                )
                .unwrap();
            node.mine_next(timestamp, wallet.public_key()).unwrap();
        }
        let ledger_hash = {
            let node = state.node.lock().await;
            let ledger_hash = node
                .chain()
                .canonical_blocks()
                .into_iter()
                .find(|block| {
                    block
                        .sidecar
                        .as_ref()
                        .is_some_and(|sidecar| !sidecar.transactions.is_empty())
                })
                .map(|block| block.hash())
                .expect("a Ledger block should include the pending transaction");
            state.ui_store.project(node.chain()).unwrap();
            ledger_hash
        };
        let response = router(state.clone())
            .oneshot(Request::get("/api/heartbeats").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let heartbeats: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let ledger_summary = heartbeats
            .as_array()
            .unwrap()
            .iter()
            .find(|heartbeat| heartbeat["block_hash"] == hex(&ledger_hash))
            .unwrap();
        assert_eq!(
            ledger_summary["ledger_miner_public_key"],
            hex(&wallet.public_key())
        );
        assert_eq!(
            ledger_summary["ledger_miner_address"],
            hex(&address_from_public_key(&wallet.public_key()))
        );
        assert_eq!(
            ledger_summary["miner_address"],
            hex(&address_from_public_key(
                &decode_hex_32(ledger_summary["miner_public_key"].as_str().unwrap(), "key")
                    .unwrap()
            ))
        );

        let response = router(state.clone())
            .oneshot(
                Request::get(format!("/api/blocks/{}", hex(&ledger_hash)))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let detail: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            detail["ledger"]["transactions"].as_array().unwrap().len(),
            1
        );
        assert_eq!(detail["ledger"]["deadline_fallback"], false);
        assert_eq!(
            detail["ledger"]["candidate_signature"]
                .as_str()
                .unwrap()
                .len(),
            128
        );
        assert!(
            detail["ledger"]["transactions"][0]["outputs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|output| output["owner"] == hex(&[77; 32]) && output["value"] == 1_000_000)
        );
        assert_eq!(detail["ledger"]["transactions"][0]["fee"], 100);
        assert_balanced(&detail["ledger"]["transactions"][0]);
        let split = &detail["ledger"]["transactions"][0]["fee_split"];
        assert_eq!(split["heartbeat_miner"]["value"], 50);
        assert_eq!(split["ledger_winner"]["value"], 50);
        assert_eq!(split["ledger_winner"]["owner"], hex(&wallet.address()));
        assert_eq!(
            split["heartbeat_miner"]["value"],
            detail["rewards"]["heartbeat"]["ledger_transaction_fees"]
        );
        assert_eq!(
            split["ledger_winner"]["value"],
            detail["rewards"]["ledger"]["ledger_transaction_fees"]
        );
        assert_eq!(detail["rewards"]["ledger"]["ledger_transaction_fees"], 50);
        assert_eq!(
            detail["rewards"]["heartbeat"]["ledger_transaction_fees"],
            50
        );
        assert_eq!(
            detail["rewards"]["ledger"]["total"].as_u64().unwrap(),
            detail["rewards"]["ledger"]["subsidy"].as_u64().unwrap() + 50
        );
        assert!(detail["rewards"]["heartbeat"]["total"].as_u64().unwrap() > 0);

        let rewards_path = format!("/api/public/rewards/{}", hex(&ledger_hash));
        let get_rewards = |router: Router, path: String| async move {
            let response = router
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };
        let rewards = get_rewards(public_wallet_router(state.clone()), rewards_path.clone()).await;
        let operator_path = format!("/api/rewards/{}", hex(&ledger_hash));
        assert_eq!(
            get_rewards(router(state.clone()), operator_path.clone()).await,
            rewards
        );
        let inputs = |side: &str| {
            rewards[side]["inputs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|input| {
                    format!(
                        "{}:{}:{}",
                        input["source"].as_str().unwrap(),
                        input["id"].as_str().unwrap_or("-"),
                        input["value"]
                    )
                })
                .collect::<Vec<_>>()
        };
        let transaction_id = detail["ledger"]["transactions"][0]["id"].as_str().unwrap();
        assert_eq!(
            inputs("ledger"),
            [
                format!("subsidy:-:{}", detail["rewards"]["ledger"]["subsidy"]),
                format!("ledger_fee_share:{transaction_id}:50"),
            ]
        );
        assert_eq!(
            inputs("heartbeat")[0],
            format!("ledger_fee_share:{transaction_id}:50")
        );
        for side in ["heartbeat", "ledger"] {
            let sum: u64 = rewards[side]["inputs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|input| input["value"].as_u64().unwrap())
                .sum();
            assert_eq!(rewards[side]["total"], detail["rewards"][side]["total"]);
            assert_eq!(rewards[side]["total"].as_u64().unwrap(), sum);
        }
        assert_eq!(rewards["ledger"]["owner"], hex(&wallet.address()));
        assert_eq!(
            rewards["heartbeat"]["owner"],
            ledger_summary["miner_address"]
        );
        // The outputs are the UTXOs consensus credited, at their own outpoints: the Heartbeat
        // payout, and the Ledger subsidy and fee share as two outputs of one settlement.
        {
            let node = state.node.lock().await;
            let block_state = node.chain().state(&ledger_hash).unwrap();
            let outputs = |side: &str| {
                rewards[side]["outputs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|output| {
                        let point = OutPoint {
                            transaction_id: decode_hex_32(
                                output["transaction_id"].as_str().unwrap(),
                                "id",
                            )
                            .unwrap(),
                            output_index: output["output_index"].as_u64().unwrap() as u32,
                        };
                        let credited = &block_state.utxos[&point];
                        assert_eq!(hex(&credited.owner), output["owner"].as_str().unwrap());
                        assert_eq!(credited.value, output["value"].as_u64().unwrap());
                        (
                            output["source"].as_str().unwrap().to_owned(),
                            point.output_index,
                        )
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(outputs("heartbeat"), [("heartbeat_payout".to_owned(), 0)]);
            assert_eq!(
                outputs("ledger"),
                [
                    ("subsidy".to_owned(), 0),
                    ("ledger_fee_share".to_owned(), 1)
                ]
            );
        }
        // Without the projection the operator gets the same breakdown from the chain, while the
        // public listener never takes the node lock.
        state.ui_store.clear().unwrap();
        assert_eq!(
            get_rewards(router(state.clone()), operator_path).await,
            rewards
        );
        let response = public_wallet_router(state.clone())
            .oneshot(Request::get(rewards_path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        state
            .ui_store
            .project(state.node.lock().await.chain())
            .unwrap();

        let response = router(state.clone())
            .oneshot(
                Request::get("/api/wallet/activity")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let activity: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let confirmed = activity["confirmed"].as_array().unwrap();
        assert!(confirmed.iter().any(|item| item["kind"] == "sent"
            // The balance delta includes the 100-unit fee and excludes wallet change.
            && item["amount"] == 1_000_100
            && item["counterparty"] == hex(&[77; 32])
            && item["id"] == detail["ledger"]["transactions"][0]["id"]));
        assert!(confirmed.iter().any(|item| item["kind"] == "ticket"));
        assert!(
            confirmed
                .iter()
                .any(|item| item["kind"] == "heartbeat_reward"
                    && item["amount"] == detail["rewards"]["heartbeat"]["total"])
        );
        assert!(confirmed.iter().any(|item| item["kind"] == "ledger_reward"
            && item["amount"] == detail["rewards"]["ledger"]["total"]));
        assert!(activity.get("utxos").is_none());

        // The mining summary adds up what the chain itself says this wallet mined, won and spent.
        let (mined, won, ticket_count, ticket_budget, ticket_fees) = {
            let node = state.node.lock().await;
            let chain = node.chain();
            let own = wallet.public_key();
            let mut totals = (0_u64, 0_u64, 0_u64, 0_u64, 0_u64);
            for block in chain.canonical_blocks() {
                let parent = block
                    .header
                    .parent
                    .and_then(|parent| chain.kept_state(&parent));
                totals.0 += u64::from(block.header.miner_public_key == own);
                totals.1 += u64::from(ledger_winner_public_key(block, parent) == Some(own));
                for ticket in block
                    .tickets
                    .iter()
                    .filter(|ticket| ticket.mining_public_key == own)
                {
                    totals.2 += 1;
                    totals.3 += ticket.budget;
                    totals.4 += parent
                        .and_then(|parent| ticket_fee(&parent.utxos, ticket))
                        .unwrap();
                }
            }
            totals
        };
        let response = router(state.clone())
            .oneshot(
                Request::get("/api/wallet/mining-summary?window=all")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let summary: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(summary["window"], "all");
        assert_eq!(summary["heartbeat_blocks"], mined);
        assert_eq!(summary["ledger_wins"], won);
        assert!(won >= 1);
        assert_eq!(summary["tickets"], ticket_count);
        assert!(ticket_count >= 1);
        assert_eq!(summary["ticket_budget"], ticket_budget);
        assert_eq!(summary["ticket_fees"], ticket_fees);
        assert!(summary["heartbeat_rewards"].as_u64().unwrap() > 0);
        assert!(
            summary["ledger_rewards"].as_u64().unwrap()
                >= detail["rewards"]["ledger"]["total"].as_u64().unwrap()
        );

        state.wallet.write().unwrap().unlocked = None;
        let response = router(state.clone())
            .oneshot(
                Request::get("/api/wallet/mining-summary")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::LOCKED);
    }

    fn management_state(
        directory: &tempfile::TempDir,
        wallet: Arc<Wallet>,
        token: &str,
    ) -> ConsensusHttpState {
        let node =
            Node::open(ConsensusChainStore::open(directory.path().join("chain.sqlite3")).unwrap())
                .unwrap();
        ConsensusHttpState {
            node_instance_id: "00112233445566778899aabbccddeeff".to_owned(),
            node: Arc::new(Mutex::new(node)),
            ui_store: ConsensusUiStore::open(directory.path().join("ui.sqlite3")).unwrap(),
            wallet: wallet_state(directory, Some(wallet)),
            operator_token_hash: Some(operator_token_hash(token).unwrap()),
            trusted_management: false,
            relay: None,
            peers: PeerRegistry::default(),
            heartbeat_mining: Arc::new(AtomicBool::new(false)),
            heartbeat_mining_workers: Arc::new(AtomicUsize::new(1)),
            heartbeat_hashes: Arc::new(AtomicU64::new(0)),
            ledger_mining: Arc::new(AtomicBool::new(false)),
            ledger_last_ticket_height: Arc::new(AtomicU64::new(0)),
            p2p_preference: Arc::new(RwLock::new(P2pPreference::default())),
            p2p_preference_path: consensus_local_state::p2p_path(directory.path()),
            p2p_runtime_addr: "127.0.0.1:9444".parse().unwrap(),
            p2p_command_line_override: false,
            p2p_advertisement: P2pAdvertisement::default(),
            pool: PoolHandle::default(),
        }
    }

    fn wallet_state(
        directory: &tempfile::TempDir,
        wallet: Option<Arc<Wallet>>,
    ) -> Arc<RwLock<WalletState>> {
        let public_key = wallet.as_ref().map(|wallet| wallet.public_key());
        Arc::new(RwLock::new(WalletState {
            path: directory.path().join("wallet.json"),
            unlocked: wallet,
            public_key,
        }))
    }

    fn json_request(path: &str, body: String, token: Option<&str>) -> Request<Body> {
        let mut builder = Request::post(path).header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        builder.body(Body::from(body)).unwrap()
    }

    fn local_json_request(path: &str, body: String) -> Request<Body> {
        Request::post(path)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::HOST, "127.0.0.1:8080")
            .header(header::ORIGIN, "http://127.0.0.1:8080")
            .body(Body::from(body))
            .unwrap()
    }

    fn authenticated_post(path: &str, token: &str) -> Request<Body> {
        Request::post(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap()
    }
}
