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
/// What payouts may exceed the earnings of the pool's own blocks by in a day unless the operator
/// sets another margin: 1,000 IUNA. An honest pool earns what it pays apart from its luck, so this
/// bounds what a fault nobody knows of yet can cost without slowing a large pool down.
pub const DEFAULT_DAILY_LOSS_LIMIT: Amount = 1_000 * UNITS_PER_IUNA;

/// Expected blocks are counted in parts of this many.
const WORK_PER_BLOCK: u64 = 1_000_000_000_000;
/// Work and blocks are halved once they reach this many blocks' worth of work, so a long honest
/// past cannot cover for much withholding later.
const LUCK_WINDOW_BLOCKS: u64 = 400;
/// The places an address mined from that its account remembers.
const MAX_SOURCES: usize = 16;
/// Luck worse than one in a million, as its natural logarithm, holds payouts.
const LUCK_LIMIT: f64 = 13.8;

/// The blocks that shares stand for and those they found, of one address or all together.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Luck {
    /// In parts of [`WORK_PER_BLOCK`].
    work: u64,
    pub found: u64,
}

impl Luck {
    /// How many blocks the shares should have found.
    pub fn expected(&self) -> f64 {
        self.work as f64 / WORK_PER_BLOCK as f64
    }

    fn count(&mut self, work: u64, found: bool) {
        self.work = self.work.saturating_add(work);
        self.found += u64::from(found);
        if self.work >= LUCK_WINDOW_BLOCKS * WORK_PER_BLOCK {
            self.work /= 2;
            self.found = self.found.div_ceil(2);
        }
    }

    fn remove(&mut self, other: &Self) {
        self.work = self.work.saturating_sub(other.work);
        self.found = self.found.saturating_sub(other.found);
    }

    fn withholds(&self) -> bool {
        withholds(self.expected(), self.found)
    }
}

/// One place an address mines from. Anyone can mine under any address, so luck is judged per place:
/// a stranger who withholds blocks under it does not stop its owner.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Source {
    pub luck: Luck,
    /// Its shares earn nothing until the operator releases the address: it found too few blocks.
    pub held: bool,
}

/// Whether finding only `found` blocks in work worth `expected` is too unlikely for an honest
/// miner. The Chernoff bound of the Poisson distribution overstates that chance, so this errs on
/// the miner's side.
fn withholds(expected: f64, found: u64) -> bool {
    let found = found as f64;
    if found >= expected {
        return false;
    }
    let shortfall = if found == 0.0 {
        expected
    } else {
        expected - found + found * (found / expected).ln()
    };
    shortfall > LUCK_LIMIT
}

/// What to pay of `due` with `budget`: the least owed first, so one large balance never holds up
/// the others, and what is left as a part of the next one.
pub fn plan_payouts(mut due: Vec<(Address, Amount)>, mut budget: Amount) -> Vec<(Address, Amount)> {
    due.sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)));
    let mut plan = Vec::new();
    for (address, owed) in due {
        let amount = owed.min(budget);
        if amount < owed && amount < MIN_PAYOUT_THRESHOLD {
            break;
        }
        budget -= amount;
        plan.push((address, amount));
    }
    plan
}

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
    /// What was sent in each of the last hours, by hours since the Unix epoch.
    #[serde(default)]
    pub sent: BTreeMap<u64, Amount>,
    /// What the pool's own blocks earned in each of them.
    #[serde(default)]
    pub earned: BTreeMap<u64, Amount>,
    /// All payouts wait for the operator: the miners together found too few blocks.
    #[serde(default)]
    pub held: bool,
    /// Of every source not on hold together. It has a window of its own: added up from the
    /// accounts, all past miners would cover for one that spreads over new addresses.
    #[serde(default)]
    luck: Luck,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct PoolAccount {
    /// Earned and not yet paid, in millionths of a unit.
    pub credit: u128,
    /// Sent so far, in units, pending payouts included.
    pub paid: Amount,
    /// Where it mined from, by IP address.
    #[serde(default)]
    pub sources: BTreeMap<String, Source>,
}

impl PoolAccount {
    /// The whole units the account is owed.
    pub fn unpaid(&self) -> Amount {
        Amount::try_from(self.credit / CREDIT_PER_UNIT).unwrap_or(Amount::MAX)
    }

    /// Whether its payouts wait for the operator: every place it mined from is on hold.
    pub fn held(&self) -> bool {
        !self.sources.is_empty() && self.sources.values().all(|source| source.held)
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

    /// Whether shares of `address` from `source` earn nothing for now.
    pub fn source_held(&self, address: &Address, source: &str) -> bool {
        self.accounts
            .get(&hex(address))
            .and_then(|account| account.sources.get(source))
            .is_some_and(|source| source.held)
    }

    /// Counts a share from `source` that had `chance` to be a block, and whether it was one. Holds
    /// the source once it found too few, and all payouts once the others together did, as when one
    /// miner spreads over many addresses. Returns whether that held anything new.
    pub fn count_work(
        &mut self,
        address: &Address,
        source: &str,
        chance: f64,
        found: bool,
    ) -> bool {
        let Some(account) = self.accounts.get_mut(&hex(address)) else {
            return false;
        };
        if !account.sources.contains_key(source) && account.sources.len() >= MAX_SOURCES {
            // The one that did least goes, and rather one that is not on hold.
            let least = account
                .sources
                .iter()
                .min_by_key(|(_, source)| (source.held, source.luck.work))
                .map(|(name, _)| name.clone());
            if let Some(least) = least {
                account.sources.remove(&least);
            }
        }
        let entry = account.sources.entry(source.to_owned()).or_default();
        if entry.held {
            return false;
        }
        let work = (chance.clamp(0.0, 1.0) * WORK_PER_BLOCK as f64) as u64;
        entry.luck.count(work, found);
        self.luck.count(work, found);
        if entry.luck.withholds() {
            entry.held = true;
            self.luck.remove(&entry.luck);
            return true;
        }
        if !self.held && self.luck.withholds() {
            self.held = true;
            return true;
        }
        false
    }

    /// Lets the payouts of `address` go on and counts its blocks anew. Without one it lifts the
    /// hold on all payouts, but not that of single addresses. Returns whether there is such an
    /// account.
    pub fn release(&mut self, address: Option<&Address>) -> bool {
        match address {
            Some(address) => match self.accounts.get_mut(&hex(address)) {
                Some(account) => account.sources.clear(),
                None => return false,
            },
            None => {
                self.held = false;
                self.luck = Luck::default();
            }
        }
        true
    }

    /// What was sent in the 24 hours before `now`, rounded up to whole hours.
    pub fn sent_last_day(&self, now: u64) -> Amount {
        last_day(&self.sent, now)
    }

    /// What the pool's blocks earned in the same time.
    pub fn earned_last_day(&self, now: u64) -> Amount {
        last_day(&self.earned, now)
    }

    /// Counts a block of the pool that became the tip.
    pub fn record_earning(&mut self, amount: Amount, now: u64) {
        add_to_day(&mut self.earned, amount, now);
    }

    /// What may still be sent now when payouts may exceed earnings by `loss_limit` in a day.
    pub fn daily_budget(&self, loss_limit: Option<Amount>, now: u64) -> Amount {
        loss_limit.map_or(Amount::MAX, |limit| {
            limit
                .saturating_add(self.earned_last_day(now))
                .saturating_sub(self.sent_last_day(now))
        })
    }

    /// The accounts not on hold and owed at least `threshold`, most owed first, with the whole units to pay.
    pub fn due(&self, threshold: Amount) -> Vec<(Address, Amount)> {
        let mut due = self
            .accounts
            .iter()
            .filter_map(|(address, account)| {
                let unpaid = account.unpaid();
                if account.held() || unpaid == 0 || unpaid < threshold {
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
        add_to_day(&mut self.sent, amount, paid_at);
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
                if let Some(sent) = self.sent.get_mut(&(payout.paid_at / 3_600)) {
                    *sent = sent.saturating_sub(payout.amount);
                }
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

/// Adds to the hour of `now` and forgets hours more than a day before it.
fn add_to_day(hours: &mut BTreeMap<u64, Amount>, amount: Amount, now: u64) {
    let hour = now / 3_600;
    *hours = hours.split_off(&hour.saturating_sub(24));
    let total = hours.entry(hour).or_default();
    *total = total.saturating_add(amount);
}

fn last_day(hours: &BTreeMap<u64, Amount>, now: u64) -> Amount {
    hours
        .range((now / 3_600).saturating_sub(24)..)
        .fold(0, |total, (_, amount)| total.saturating_add(*amount))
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
    fn payouts_fit_the_budget_and_the_largest_balance_gets_what_is_left() {
        let (small, middle, large) = ([1; 32], [2; 32], [3; 32]);
        let unit = MIN_PAYOUT_THRESHOLD;
        let due = vec![(large, 100 * unit), (middle, 5 * unit), (small, 2 * unit)];
        assert_eq!(
            plan_payouts(due.clone(), Amount::MAX),
            [(small, 2 * unit), (middle, 5 * unit), (large, 100 * unit)]
        );
        assert_eq!(
            plan_payouts(due.clone(), 17 * unit),
            [(small, 2 * unit), (middle, 5 * unit), (large, 10 * unit)]
        );
        // A part too small to be worth a transaction output waits.
        assert_eq!(
            plan_payouts(due.clone(), 8 * unit - 1),
            [(small, 2 * unit), (middle, 5 * unit)]
        );
        assert!(plan_payouts(due, 0).is_empty());
    }

    #[test]
    fn the_last_day_counts_what_was_sent_and_forgets_it_after() {
        let mut ledger = PoolLedger::default();
        let start = 1_700_000_000;
        ledger.record_payout(&[1; 32], 7, 0, "aa".repeat(32), start, 0);
        ledger.record_payout(&[2; 32], 5, 0, "bb".repeat(32), start + 3_600, 0);
        assert_eq!(ledger.sent_last_day(start + 3_600), 12);
        assert_eq!(ledger.sent_last_day(start + 24 * 3_600), 12);
        assert_eq!(ledger.sent_last_day(start + 25 * 3_600), 5);
        assert_eq!(ledger.sent_last_day(start + 26 * 3_600), 0);
        // A clock set back never frees any of it.
        assert_eq!(ledger.sent_last_day(start - 48 * 3_600), 12);
        ledger.record_payout(&[1; 32], 1, 0, "cc".repeat(32), start + 48 * 3_600, 0);
        assert_eq!(ledger.sent.len(), 1);
        let saved = serde_json::to_string(&ledger).unwrap();
        assert_eq!(serde_json::from_str::<PoolLedger>(&saved).unwrap(), ledger);
    }

    /// `count` shares from `source`, each a whole block's worth of work.
    fn work(ledger: &mut PoolLedger, address: u8, source: &str, count: u32, found: bool) -> bool {
        ledger.credit(&[address; 32], CREDIT_PER_UNIT);
        (0..count).fold(false, |held, _| {
            ledger.count_work(&[address; 32], source, 1.0, found) || held
        })
    }

    #[test]
    fn a_source_that_finds_too_few_blocks_is_held_until_released() {
        let mut ledger = PoolLedger::default();
        work(&mut ledger, 1, "honest", 200, true);
        // Thirteen blocks of bad luck still happen.
        assert!(!work(&mut ledger, 2, "cheat", 13, false));
        assert!(work(&mut ledger, 2, "cheat", 1, false));
        assert!(ledger.source_held(&[2; 32], "cheat"));
        assert!(!ledger.held);
        assert!(ledger.due(1).iter().all(|(address, _)| *address == [1; 32]));
        assert!(!ledger.release(Some(&[9; 32])));
        assert!(ledger.release(Some(&[2; 32])));
        assert!(!ledger.source_held(&[2; 32], "cheat"));
        assert_eq!(ledger.due(1).len(), 2);
    }

    #[test]
    fn a_stranger_who_withholds_under_an_address_does_not_stop_its_owner() {
        let mut ledger = PoolLedger::default();
        work(&mut ledger, 1, "owner", 1, true);
        assert!(work(&mut ledger, 1, "stranger", 20, false));
        assert!(ledger.source_held(&[1; 32], "stranger"));
        assert!(!ledger.source_held(&[1; 32], "owner"));
        assert!(!ledger.accounts[&hex(&[1; 32])].held());
        assert_eq!(ledger.due(1).len(), 1);
        // Nor do many of them make the account forget the hold or grow without bound.
        for index in 0..40 {
            work(&mut ledger, 1, &format!("place {index}"), 1, true);
        }
        assert!(ledger.source_held(&[1; 32], "stranger"));
        assert_eq!(ledger.accounts[&hex(&[1; 32])].sources.len(), MAX_SOURCES);
    }

    #[test]
    fn withholding_spread_over_many_addresses_holds_every_payout() {
        let mut ledger = PoolLedger::default();
        // Honest miners of long ago do not cover for it.
        for index in 0..50 {
            work(&mut ledger, index, "honest", 300, true);
        }
        let mut held = false;
        for index in 100..115 {
            held |= work(&mut ledger, index, "cheat", 10, false);
        }
        assert!(held && ledger.held);
        assert!(ledger.accounts.values().all(|account| !account.held()));
        assert!(ledger.release(None));
        assert!(!ledger.held && !work(&mut ledger, 100, "cheat", 1, false));

        // Lifting that hold leaves an address with one of its own on hold.
        assert!(work(&mut ledger, 100, "cheat", 10, false));
        assert!(ledger.release(None));
        assert!(ledger.accounts[&hex(&[100; 32])].held());
    }

    #[test]
    fn luck_tells_withholding_from_chance() {
        assert!(!withholds(0.0, 0));
        assert!(!withholds(10.0, 12));
        assert!(!withholds(100.0, 60));
        assert!(withholds(100.0, 40));
        assert!(!withholds(1e6, 996_000));
        assert!(withholds(1e6, 900_000));
        // An honest past is halved, so it does not hide later withholding for long.
        let mut ledger = PoolLedger::default();
        assert!(!work(&mut ledger, 1, "cheat", 10_000, true));
        assert!(work(&mut ledger, 1, "cheat", 150, false));
    }

    #[test]
    fn payouts_may_exceed_what_the_pools_blocks_earned_by_the_daily_loss_limit() {
        let mut ledger = PoolLedger::default();
        let now = 1_700_000_000;
        assert_eq!(ledger.daily_budget(None, now), Amount::MAX);
        assert_eq!(ledger.daily_budget(Some(10), now), 10);
        ledger.record_earning(100, now);
        assert_eq!(ledger.daily_budget(Some(10), now), 110);
        ledger.record_payout(&[1; 32], 105, 0, "aa".repeat(32), now, 0);
        assert_eq!(ledger.daily_budget(Some(10), now), 5);
        ledger.record_payout(&[1; 32], 50, 0, "bb".repeat(32), now, 0);
        assert_eq!(ledger.daily_budget(Some(10), now), 0);
        assert_eq!(ledger.daily_budget(Some(10), now + 26 * 3_600), 10);
    }

    #[test]
    fn a_dropped_payout_gives_its_part_of_the_daily_limit_back() {
        let mut ledger = PoolLedger::default();
        let now = 1_700_000_000;
        ledger.record_payout(&[1; 32], 7, 0, "aa".repeat(32), now, 0);
        ledger.record_payout(&[2; 32], 5, 0, "bb".repeat(32), now, 0);
        ledger.drop_payout(&"aa".repeat(32));
        assert_eq!(ledger.sent_last_day(now), 5);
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
