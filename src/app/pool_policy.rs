//! How the node's mining pool pays the miners that connect to it. None of these choices are
//! consensus rules: consensus only checks the reward split a header names.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::consensus::{
    Address, Amount, LEDGER_TARGET_INTERVAL_HEARTBEATS, Network, REWARD_SHARE_DENOMINATOR,
    RewardShare, Transaction, UNITS_PER_IUNA,
};

/// How a pool divides a block's Heartbeat payout. Solo pays through the header's reward split, so
/// its miners never depend on the node to pass their reward on; FPPS pays them from the node's
/// wallet instead.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PoolMode {
    /// Each miner works on its own blocks: a block it finds pays it the whole Heartbeat payout
    /// less the node's fee.
    #[default]
    Solo,
    /// Full pay per share: every miner works on the node's blocks, which pay the node's key, and
    /// each accepted share earns its expected part of the block's Heartbeat payout, fees included
    /// and capped by [`priced_payout`], less the node's fee, whether or not the pool finds the
    /// block. The node pays
    /// what a miner earned from its wallet once it reaches the payout threshold.
    Fpps,
}

/// The template key of every FPPS miner: they all mine the same block.
const FPPS_TEMPLATE_KEY: Address = [0; 32];

impl PoolMode {
    /// Miners whose work pays the same addresses share one block template. A solo miner gets
    /// its own; FPPS miners all share the node's.
    pub fn template_key(self, miner: Address) -> Address {
        match self {
            Self::Solo => miner,
            Self::Fpps => FPPS_TEMPLATE_KEY,
        }
    }

    /// The reward split of a template, given its key and the node's fee. The node's share is what
    /// the split leaves, which consensus pays to the template's miner key: the node's own.
    pub fn reward_split(self, key: Address, fee_basis_points: u16) -> Vec<RewardShare> {
        match self {
            Self::Solo => {
                let basis_points = REWARD_SHARE_DENOMINATOR.saturating_sub(fee_basis_points);
                if basis_points == 0 {
                    return Vec::new();
                }
                vec![RewardShare {
                    address: key,
                    basis_points,
                }]
            }
            // The node takes the whole payout and pays its miners per share.
            Self::Fpps => Vec::new(),
        }
    }

    pub fn pays_per_share(self) -> bool {
        self == Self::Fpps
    }
}

/// Earned FPPS credit is counted in millionths of a unit, so the small shares add up.
pub const CREDIT_PER_UNIT: u128 = 1_000_000;

/// The payout threshold unless the operator sets another: 1 IUNA.
pub const DEFAULT_PAYOUT_THRESHOLD: Amount = UNITS_PER_IUNA;
/// Each payout is a Ledger transaction, so a lower threshold would only crowd the mempool.
pub const MIN_PAYOUT_THRESHOLD: Amount = UNITS_PER_IUNA / 100;

/// The Heartbeat payout FPPS prices shares by: the block's own, but at most one Heartbeat's part of
/// the next Ledger reward. Anyone can raise a template's payout with a large ticket or fee, and
/// get that back by withholding the pool's block and mining it elsewhere; the reward is not theirs
/// to raise.
pub fn priced_payout(block_payout: Amount, next_ledger_reward: Amount) -> Amount {
    block_payout.min(next_ledger_reward / LEDGER_TARGET_INTERVAL_HEARTBEATS)
}

/// What one FPPS share earns, in millionths of a unit: the chance that a share of its difficulty
/// is a block, its difficulty over the network's, times the block's Heartbeat payout less the
/// node's fee.
pub fn share_credit(
    share_difficulty: f64,
    network_difficulty: f64,
    block_payout: Amount,
    fee_basis_points: u16,
) -> u128 {
    if !(share_difficulty > 0.0 && network_difficulty > 0.0 && network_difficulty.is_finite()) {
        return 0;
    }
    let chance = (share_difficulty / network_difficulty).min(1.0);
    let kept = u128::from(REWARD_SHARE_DENOMINATOR.saturating_sub(fee_basis_points));
    let miners_part =
        u128::from(block_payout) * CREDIT_PER_UNIT * kept / u128::from(REWARD_SHARE_DENOMINATOR);
    // A float to integer cast saturates and floors, which favours the node by under a millionth.
    (miners_part as f64 * chance) as u128
}

/// Settled payouts kept for the operator to look back on; pending ones are always kept.
pub const MAX_PAYOUT_RECORDS: usize = 50;
/// Every address that earns a share gets an account, so their number is capped: beyond it the
/// pool refuses new addresses instead of forgetting what it owes old ones.
pub const MAX_LEDGER_ACCOUNTS: usize = 10_000;
/// A payout is settled once its transaction is this deep in the chain.
pub const PAYOUT_CONFIRMATIONS: u64 = 6;

/// What the pool owes its FPPS miners and what it paid them. Addresses and transaction IDs are
/// hex, as JSON needs string keys.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct PoolLedger {
    #[serde(default)]
    pub accounts: BTreeMap<String, PoolAccount>,
    /// The latest payouts, oldest first.
    #[serde(default)]
    pub payouts: VecDeque<PoolPayout>,
    /// The transactions of pending payouts by ID, to send again when the mempool loses them.
    #[serde(default)]
    pub transactions: BTreeMap<String, Transaction>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct PoolAccount {
    /// Earned and not yet paid, in millionths of a unit.
    pub credit: u128,
    /// Sent so far, in units, pending payouts included.
    pub paid: Amount,
}

impl PoolAccount {
    /// The whole units the account is owed.
    pub fn unpaid(&self) -> Amount {
        Amount::try_from(self.credit / CREDIT_PER_UNIT).unwrap_or(Amount::MAX)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PayoutStatus {
    /// In the mempool, or in the chain but not yet [`PAYOUT_CONFIRMATIONS`] deep.
    Pending,
    Confirmed,
    /// Can no longer be mined; the amount is owed again.
    Dropped,
}

/// One miner's part of a payout transaction, which can pay several.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PoolPayout {
    pub address: String,
    pub amount: Amount,
    /// The Ledger fee of the whole transaction, which the node pays on top.
    pub fee: Amount,
    pub transaction: String,
    pub paid_at: u64,
    /// The tip when the transaction was sent; it can only be mined above it.
    pub sent_at_height: u64,
    pub status: PayoutStatus,
}

impl PoolLedger {
    /// Whether `address` may earn credit: it has an account, or there is room for one.
    pub fn can_credit(&self, address: &Address) -> bool {
        self.accounts.len() < MAX_LEDGER_ACCOUNTS || self.accounts.contains_key(&hex(address))
    }

    pub fn credit(&mut self, address: &Address, credit: u128) {
        if credit == 0 || !self.can_credit(address) {
            return;
        }
        let account = self.accounts.entry(hex(address)).or_default();
        account.credit = account.credit.saturating_add(credit);
    }

    /// The accounts owed at least `threshold`, most owed first, with the whole units to pay.
    pub fn due(&self, threshold: Amount) -> Vec<(Address, Amount)> {
        let mut due = self
            .accounts
            .iter()
            .filter_map(|(address, account)| {
                let unpaid = account.unpaid();
                if unpaid == 0 || unpaid < threshold {
                    return None;
                }
                Some((parse_address(address)?, unpaid))
            })
            .collect::<Vec<_>>();
        due.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
        due
    }

    /// Takes `amount` off what `address` is owed, for a payout just sent.
    pub fn record_payout(
        &mut self,
        address: &Address,
        amount: Amount,
        fee: Amount,
        transaction: String,
        paid_at: u64,
        sent_at_height: u64,
    ) {
        let account = self.accounts.entry(hex(address)).or_default();
        account.credit = account
            .credit
            .saturating_sub(u128::from(amount) * CREDIT_PER_UNIT);
        account.paid = account.paid.saturating_add(amount);
        self.payouts.push_back(PoolPayout {
            address: hex(address),
            amount,
            fee,
            transaction,
            paid_at,
            sent_at_height,
            status: PayoutStatus::Pending,
        });
        self.prune_payouts();
    }

    /// Pending payout transactions with the height each was sent at.
    pub fn pending_transactions(&self) -> BTreeMap<String, u64> {
        let mut pending = BTreeMap::new();
        for payout in &self.payouts {
            if payout.status == PayoutStatus::Pending {
                pending
                    .entry(payout.transaction.clone())
                    .and_modify(|height: &mut u64| *height = (*height).min(payout.sent_at_height))
                    .or_insert(payout.sent_at_height);
            }
        }
        pending
    }

    pub fn confirm_payout(&mut self, transaction: &str) {
        self.transactions.remove(transaction);
        for payout in &mut self.payouts {
            if payout.transaction == transaction && payout.status == PayoutStatus::Pending {
                payout.status = PayoutStatus::Confirmed;
            }
        }
        self.prune_payouts();
    }

    /// A payout transaction that will not be mined: what it sent is owed again.
    pub fn drop_payout(&mut self, transaction: &str) {
        self.transactions.remove(transaction);
        let mut returned = Vec::new();
        for payout in &mut self.payouts {
            if payout.transaction == transaction && payout.status == PayoutStatus::Pending {
                payout.status = PayoutStatus::Dropped;
                returned.push((payout.address.clone(), payout.amount));
            }
        }
        for (address, amount) in returned {
            let account = self.accounts.entry(address).or_default();
            account.credit = account
                .credit
                .saturating_add(u128::from(amount) * CREDIT_PER_UNIT);
            account.paid = account.paid.saturating_sub(amount);
        }
        self.prune_payouts();
    }

    /// Forgets the oldest settled payouts beyond [`MAX_PAYOUT_RECORDS`].
    fn prune_payouts(&mut self) {
        let mut excess = self.payouts.len().saturating_sub(MAX_PAYOUT_RECORDS);
        self.payouts.retain(|payout| {
            if excess > 0 && payout.status != PayoutStatus::Pending {
                excess -= 1;
                return false;
            }
            true
        });
    }

    /// Whole units owed to every miner together.
    pub fn owed(&self) -> Amount {
        self.accounts
            .values()
            .fold(0, |total, account| total.saturating_add(account.unpaid()))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn parse_address(text: &str) -> Option<Address> {
    parse_worker(text)
        .filter(|(_, worker)| worker.is_empty())
        .map(|(address, _)| address)
}

/// The Stratum port a node offers unless told otherwise: the usual 3333, and another one on
/// testnet so one host can run a pool for each network.
pub fn default_stratum_port(network: Network) -> u16 {
    match network {
        Network::Mainnet => 3333,
        Network::Testnet => 13333,
    }
}

/// Parses a Stratum user name: the payout address in hex, optionally followed by `.` and a
/// worker name as mining firmware and pools commonly use.
pub fn parse_worker(user: &str) -> Option<(Address, String)> {
    let user = user.trim();
    let (address, worker) = user.split_once('.').unwrap_or((user, ""));
    if address.len() != 64 {
        return None;
    }
    let mut bytes = [0; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(address.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }
    let worker = worker
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_WORKER_NAME_CHARS)
        .collect();
    Some((bytes, worker))
}

/// Worker names are labels for the operator; longer ones are cut.
pub const MAX_WORKER_NAME_CHARS: usize = 64;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solo_pays_the_miner_all_but_the_fee() {
        let miner = [7; 32];
        assert_eq!(PoolMode::Solo.template_key(miner), miner);
        assert_eq!(
            PoolMode::Solo.reward_split(miner, 0),
            [RewardShare {
                address: miner,
                basis_points: 10_000
            }]
        );
        assert_eq!(
            PoolMode::Solo.reward_split(miner, 150),
            [RewardShare {
                address: miner,
                basis_points: 9_850
            }]
        );
        // A fee of everything leaves no share; the node's key then takes the whole payout.
        assert!(PoolMode::Solo.reward_split(miner, 10_000).is_empty());
    }

    #[test]
    fn fpps_miners_share_one_template_that_pays_the_node() {
        assert_eq!(
            PoolMode::Fpps.template_key([7; 32]),
            PoolMode::Fpps.template_key([8; 32])
        );
        assert!(PoolMode::Fpps.reward_split([7; 32], 150).is_empty());
        assert!(PoolMode::Fpps.pays_per_share());
        assert!(!PoolMode::Solo.pays_per_share());
        assert_eq!(
            serde_json::from_str::<PoolMode>("\"fpps\"").unwrap(),
            PoolMode::Fpps
        );
    }

    #[test]
    fn shares_are_priced_by_the_payout_up_to_a_heartbeats_part_of_the_ledger_reward() {
        let reward = 50 * UNITS_PER_IUNA;
        let cap = 5 * UNITS_PER_IUNA;
        assert_eq!(priced_payout(0, reward), 0);
        assert_eq!(priced_payout(cap - 1, reward), cap - 1);
        assert_eq!(priced_payout(cap, reward), cap);
        assert_eq!(priced_payout(cap + 1, reward), cap);
        assert_eq!(priced_payout(Amount::MAX, reward), cap);
        assert_eq!(priced_payout(cap, reward / 2), cap / 2);
    }

    #[test]
    fn a_share_earns_its_chance_of_the_payout_less_the_fee() {
        // A share of a thousandth of the network difficulty earns a thousandth of the payout.
        assert_eq!(
            share_credit(1_000.0, 1_000_000.0, 50 * UNITS_PER_IUNA, 0),
            5_000_000 * CREDIT_PER_UNIT
        );
        assert_eq!(
            share_credit(1_000.0, 1_000_000.0, 50 * UNITS_PER_IUNA, 200),
            4_900_000 * CREDIT_PER_UNIT
        );
        // Below a unit a share still counts.
        assert_eq!(share_credit(1.0, 1e6, 100, 0), 100);
        // Never more than the whole block, however the difficulties compare.
        assert_eq!(share_credit(2.0, 1.0, 100, 0), 100 * CREDIT_PER_UNIT);
        for (share, network) in [
            (0.0, 1.0),
            (1.0, 0.0),
            (1.0, f64::INFINITY),
            (f64::NAN, 1.0),
        ] {
            assert_eq!(share_credit(share, network, 100, 0), 0);
        }
        assert_eq!(share_credit(1.0, 1.0, 100, 10_000), 0);
    }

    #[test]
    fn the_ledger_pays_whole_units_once_an_account_reaches_the_threshold() {
        let (small, large) = ([1; 32], [2; 32]);
        let mut ledger = PoolLedger::default();
        ledger.credit(&small, 99 * CREDIT_PER_UNIT + 999_999);
        ledger.credit(&large, 150 * CREDIT_PER_UNIT);
        ledger.credit(&large, 500_000);
        ledger.credit(&[3; 32], 0);
        assert_eq!(ledger.accounts.len(), 2);
        assert_eq!(ledger.owed(), 249);
        assert_eq!(ledger.due(100), [(large, 150)]);
        assert_eq!(ledger.due(99), [(large, 150), (small, 99)]);

        let transaction = "ab".repeat(32);
        ledger.record_payout(&large, 150, 3, transaction.clone(), 1_700_000_000, 40);
        // The fraction stays owed.
        assert_eq!(ledger.accounts[&hex(&large)].credit, 500_000);
        assert_eq!(ledger.accounts[&hex(&large)].paid, 150);
        assert_eq!(ledger.due(1), [(small, 99)]);
        assert_eq!(
            ledger.pending_transactions(),
            BTreeMap::from([(transaction.clone(), 40)])
        );

        // It survives a round trip through JSON, credit beyond 64 bits included.
        ledger.credit(&small, u128::from(u64::MAX) * 4);
        let saved = serde_json::to_string(&ledger).unwrap();
        assert_eq!(serde_json::from_str::<PoolLedger>(&saved).unwrap(), ledger);
    }

    #[test]
    fn a_dropped_payout_is_owed_again_and_a_confirmed_one_settles() {
        let (first, second) = ([1; 32], [2; 32]);
        let mut ledger = PoolLedger::default();
        ledger.credit(&first, 10 * CREDIT_PER_UNIT);
        ledger.credit(&second, 20 * CREDIT_PER_UNIT);
        let (dropped, mined) = ("aa".repeat(32), "bb".repeat(32));
        // One transaction pays both.
        ledger.record_payout(&first, 10, 2, dropped.clone(), 0, 5);
        ledger.record_payout(&second, 20, 2, dropped.clone(), 0, 5);
        assert_eq!(ledger.owed(), 0);
        ledger.drop_payout(&dropped);
        assert_eq!(ledger.owed(), 30);
        assert_eq!(ledger.accounts[&hex(&second)].paid, 0);
        assert!(ledger.pending_transactions().is_empty());
        // Dropping twice returns nothing more.
        ledger.drop_payout(&dropped);
        assert_eq!(ledger.owed(), 30);

        ledger.record_payout(&first, 10, 2, mined.clone(), 0, 6);
        ledger.confirm_payout(&mined);
        ledger.drop_payout(&mined);
        assert_eq!(ledger.owed(), 20);
        assert_eq!(
            ledger.payouts.back().unwrap().status,
            PayoutStatus::Confirmed
        );
    }

    #[test]
    fn settled_payouts_are_pruned_but_pending_ones_kept() {
        let mut ledger = PoolLedger::default();
        let pending = "cc".repeat(32);
        ledger.record_payout(&[1; 32], 1, 0, pending.clone(), 0, 0);
        for index in 0..MAX_PAYOUT_RECORDS + 5 {
            let transaction = format!("{index:064x}");
            ledger.record_payout(&[2; 32], 1, 0, transaction.clone(), 0, 0);
            ledger.confirm_payout(&transaction);
        }
        assert_eq!(ledger.payouts.len(), MAX_PAYOUT_RECORDS);
        assert_eq!(ledger.payouts[0].transaction, pending);
    }

    #[test]
    fn new_addresses_earn_nothing_once_the_ledger_is_full() {
        let mut ledger = PoolLedger::default();
        for index in 0..MAX_LEDGER_ACCOUNTS {
            let mut address = [0; 32];
            address[..8].copy_from_slice(&(index as u64).to_be_bytes());
            ledger.credit(&address, 1);
        }
        assert!(!ledger.can_credit(&[0xff; 32]));
        ledger.credit(&[0xff; 32], 1);
        assert_eq!(ledger.accounts.len(), MAX_LEDGER_ACCOUNTS);
        // Known miners keep earning.
        assert!(ledger.can_credit(&[0; 32]));
        ledger.credit(&[0; 32], 1);
        assert_eq!(ledger.accounts[&hex(&[0; 32])].credit, 2);
    }

    #[test]
    fn worker_names_carry_a_hex_address_and_an_optional_label() {
        let address = "ab".repeat(32);
        assert_eq!(parse_worker(&address), Some(([0xab; 32], String::new())));
        assert_eq!(
            parse_worker(&format!("{address}.bitaxe-1")),
            Some(([0xab; 32], "bitaxe-1".to_owned()))
        );
        assert_eq!(
            parse_worker(&format!(" {}.{} ", address.to_uppercase(), "x".repeat(100))),
            Some(([0xab; 32], "x".repeat(MAX_WORKER_NAME_CHARS)))
        );
        for invalid in [
            "",
            "bc1qexample",
            &"ab".repeat(31),
            &"zz".repeat(32),
            "é".repeat(32).as_str(),
        ] {
            assert_eq!(parse_worker(invalid), None, "{invalid}");
        }
    }
}
