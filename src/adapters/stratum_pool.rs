//! The node's mining pool: a Stratum v1 server, so mining hardware such as a Bitaxe can mine
//! Heartbeats. Work comes from the node's own block templates. Each block pays through its
//! header's reward split as the pool mode decides, and the node's fee is what the split leaves for
//! the node's own key. In FPPS mode the split leaves everything to the node, and the pool credits
//! every share and pays its miners from the node wallet. Nothing here is consensus: a share is
//! only this pool's bookkeeping, and a block a miner finds is checked by the node like any other.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc, Mutex as StdMutex, RwLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinSet,
};

use crate::{
    adapters::{
        consensus_local_state::{self, PoolPreference},
        consensus_network::{ConsensusRelay, SharedConsensusNode},
        consensus_store::ConsensusChainStore,
    },
    app::consensus_node::{Node, PreparedHeartbeat, minimum_relay_fee},
    app::pool_policy::{
        PAYOUT_CONFIRMATIONS, PoolAccount, PoolLedger, PoolMode, PoolPayout, parse_worker,
        plan_payouts, priced_payout, share_credit,
    },
    app::wallet_commands::{Wallet, max_transaction_inputs, transaction_size},
    consensus::{
        Address, Amount, ConsensusState, Hash, HeartbeatBlock, Output, PublicKey, chain_params,
        expected_target, subsidy,
    },
};

/// BIP320's general-purpose version bits, the ones a miner may roll.
pub const VERSION_ROLLING_MASK: u32 = 0x1fff_e000;
/// Bytes of extranonce 1 the pool assigns per connection and of extranonce 2 the miner rolls.
/// Together they are the header's 8-byte extranonce.
const EXTRANONCE1_BYTES: usize = 4;
const EXTRANONCE2_BYTES: usize = 4;
/// Difficulty 1 as Stratum counts it: Bitcoin's `0xffff * 2^208`.
const DIFFICULTY_ONE: f64 = 2.695_953_529_101_131e67;
/// A connection that sends this many rejected shares in a row is closed: each costs hashing.
const MAX_REJECTIONS_IN_A_ROW: u32 = 100;
/// Where a miner starts. In solo mode it may suggest another difficulty; FPPS pays by difficulty, so
/// there only the pool sets it.
const DEFAULT_DIFFICULTY: f64 = 1_024.0;
/// Share difficulties are never set lower, which mining firmware may refuse.
const MIN_DIFFICULTY: f64 = 1.0;
/// Vardiff aims at one share per this many seconds per connection.
const TARGET_SHARE_SECS: f64 = 10.0;
/// And re-aims at most this often.
const RETARGET_SECS: f64 = 60.0;
/// Hashrate is estimated over the shares of this window.
const HASHRATE_WINDOW: Duration = Duration::from_secs(600);
/// Templates are rebuilt this often on the same tip, so new tickets and timestamps get in.
const TEMPLATE_REFRESH: Duration = Duration::from_secs(30);
const TIP_POLL: Duration = Duration::from_millis(250);
pub const MAX_POOL_CONNECTIONS: usize = 512;
/// Miners behind one NAT share an address, so this leaves room for a home full of them.
const MAX_CONNECTIONS_PER_IP: usize = 16;
/// Once the pool is more than half full, a miner without an accepted share for this long is
/// closed. Its difficulty falls every quiet minute, so by then only an idle or extremely slow
/// miner has found nothing.
const SHARE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Refused connections are logged at most this often.
const REFUSAL_LOG: Duration = Duration::from_secs(60);
/// Shares kept for the hashrate estimate per connection, however fast they come.
const MAX_HASHRATE_SAMPLES: usize = 4_096;
/// Each payout key costs a template per refresh, so a flood of addresses cannot cost more.
const MAX_TEMPLATE_KEYS: usize = 16;
const MAX_LINE_BYTES: usize = 16 * 1024;
const AUTHORIZE_TIMEOUT: Duration = Duration::from_secs(60);
const IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Jobs a connection may still submit to on the current tip.
const MAX_JOBS_PER_CONNECTION: usize = 16;
const MAX_FOUND_BLOCKS: usize = 50;
/// The latest templates whose shares a connection remembers. More than it has jobs, so a template
/// it can still submit to is never forgotten, which would let a share count twice.
const MAX_SEEN_TEMPLATES: usize = 2 * MAX_JOBS_PER_CONNECTION;
const MAX_USER_AGENT_CHARS: usize = 64;
/// FPPS credit is saved this often while shares come in; a crash loses at most this much.
const LEDGER_SAVE: Duration = Duration::from_secs(10);
/// And owed miners are paid this often.
const PAYOUT_INTERVAL: Duration = Duration::from_secs(60);
/// How far below the tip it was sent at a payout is looked for: a reorg can mine it lower.
const PAYOUT_SCAN_MARGIN: u64 = 256;
/// Miners one payout transaction pays at most; the rest wait for the next round.
const MAX_PAYOUT_RECIPIENTS: usize = 64;
/// The FPPS accounts the operator sees, most owed first.
const MAX_ACCOUNT_VIEWS: usize = 100;

/// A port that would not open is tried again this often. The pool and its status page change ports
/// independently, so one may want the port the other is about to release.
pub(super) const BIND_RETRY: Duration = Duration::from_secs(1);

/// The node key that receives what a reward split leaves: the node wallet's, which exists even
/// while the wallet is locked.
pub type PayoutKey = Arc<dyn Fn() -> Option<PublicKey> + Send + Sync>;

/// The node wallet while it is unlocked, which FPPS pays its miners from.
pub type PayoutWallet = Arc<dyn Fn() -> Option<Arc<Wallet>> + Send + Sync>;

/// The pool's settings, live status and statistics, shared with the HTTP API.
#[derive(Clone)]
pub struct PoolHandle {
    shared: Arc<PoolShared>,
}

struct PoolShared {
    preference: RwLock<PoolPreference>,
    preference_path: Option<PathBuf>,
    /// Bumped on every preference change; the server rebinds when the port or switch changed.
    changes: watch::Sender<u64>,
    status: StdMutex<ServerStatus>,
    stats_status: StdMutex<StatsStatus>,
    miners: StdMutex<BTreeMap<u64, MinerStats>>,
    blocks: StdMutex<VecDeque<FoundBlockView>>,
    /// The network difficulty of the current work, for the operator.
    network_difficulty: StdMutex<Option<f64>>,
    /// What FPPS miners earned and were paid, saved next to the preference.
    ledger: StdMutex<PoolLedger>,
    ledger_path: Option<PathBuf>,
    /// Held from copying the ledger until the copy is written, so no older one replaces a newer.
    ledger_saves: StdMutex<()>,
    /// Credit came in since the ledger was last saved.
    ledger_dirty: AtomicBool,
    /// Why the last payout round could not pay everyone it owed.
    payout_error: StdMutex<Option<String>>,
    limits: ConnectionLimits,
    /// Connections refused for want of a slot since the node started.
    refused_connections: AtomicU64,
}

/// How many connections the pool serves. Only tests use other limits than the default.
#[derive(Clone, Copy, Debug)]
struct ConnectionLimits {
    total: usize,
    per_ip: usize,
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            total: MAX_POOL_CONNECTIONS,
            per_ip: MAX_CONNECTIONS_PER_IP,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ServerStatus {
    listening: Option<SocketAddr>,
    error: Option<String>,
    work_error: Option<String>,
}

/// Where the public status page listens, or why it does not.
#[derive(Clone, Debug, Default)]
struct StatsStatus {
    listening: Option<SocketAddr>,
    error: Option<String>,
}

#[derive(Clone, Debug)]
struct MinerStats {
    worker: String,
    address: Option<Address>,
    user_agent: String,
    remote: SocketAddr,
    connected_at: u64,
    difficulty: f64,
    accepted: u64,
    rejected: u64,
    stale: u64,
    best_share: f64,
    last_share_at: Option<u64>,
    window: VecDeque<(Instant, f64)>,
    connected: Instant,
}

impl MinerStats {
    fn hashrate(&self, now: Instant) -> f64 {
        // A full sample buffer covers less than the window: measure from its oldest share.
        let start = match self.window.front() {
            Some((oldest, _)) if self.window.len() >= MAX_HASHRATE_SAMPLES => *oldest,
            _ => self.connected,
        };
        let span = now.duration_since(start).min(HASHRATE_WINDOW).as_secs_f64();
        if span < 1.0 {
            return 0.0;
        }
        let work: f64 = self
            .window
            .iter()
            .filter(|(at, _)| now.duration_since(*at) <= HASHRATE_WINDOW)
            .map(|(_, difficulty)| difficulty)
            // Not `sum`: an empty float sum is -0.0, which reads oddly in JSON.
            .fold(0.0, |total, difficulty| total + difficulty);
        work * 4_294_967_296.0 / span
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct PoolView {
    pub enabled: bool,
    pub port: u16,
    pub mode: PoolMode,
    pub fee_basis_points: u16,
    pub payout_threshold: Amount,
    /// Units FPPS payouts may exceed the pool's earnings by in 24 hours, if limited, and what it
    /// sent and earned in the last 24.
    pub daily_loss_limit: Option<Amount>,
    pub paid_last_day: Amount,
    pub earned_last_day: Amount,
    /// Every payout waits for the operator: the miners together found too few blocks.
    pub payouts_held: bool,
    pub listening: Option<String>,
    pub error: Option<String>,
    pub work_error: Option<String>,
    pub activation_height: u64,
    pub network_difficulty: Option<f64>,
    pub hashrate: f64,
    pub max_connections: usize,
    /// Connections refused since the node started, because the pool or their IP address had no
    /// slot left.
    pub refused_connections: u64,
    pub miners: Vec<MinerView>,
    pub blocks: Vec<FoundBlockView>,
    /// What the pool owes its FPPS miners together, in units.
    pub owed: Amount,
    /// The FPPS accounts, most owed first.
    pub accounts: Vec<AccountView>,
    /// The latest FPPS payouts, newest first.
    pub payouts: Vec<PoolPayout>,
    pub payout_error: Option<String>,
    /// The public status page's port; none keeps it off.
    pub stats_port: Option<u16>,
    pub stats_listening: Option<String>,
    pub stats_error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AccountView {
    pub address: String,
    /// Owed, in units; fractions of a unit stay owed until they add up.
    pub unpaid: Amount,
    pub paid: Amount,
    /// The blocks its latest shares should have found, and those they did.
    pub expected_blocks: f64,
    pub found_blocks: u64,
    /// Its payouts wait for the operator, as every place it mined from is on hold.
    pub held: bool,
    /// The IP addresses on hold: they found too few blocks for their shares, which earn nothing.
    pub held_sources: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct MinerView {
    pub id: u64,
    pub worker: String,
    pub address: Option<String>,
    pub user_agent: String,
    pub remote: String,
    pub connected_at: u64,
    pub difficulty: f64,
    pub accepted: u64,
    pub rejected: u64,
    pub stale: u64,
    pub best_share: f64,
    pub last_share_at: Option<u64>,
    pub hashrate: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct FoundBlockView {
    pub height: u64,
    pub block_hash: String,
    pub worker: String,
    pub address: String,
    pub found_at: u64,
    /// `accepted` when it became the tip, `orphaned` when the node already had another block,
    /// otherwise why the node refused it.
    pub result: String,
}

impl Default for PoolHandle {
    /// A closed pool whose settings are not saved, for tests.
    fn default() -> Self {
        Self::new(PoolPreference::default(), None)
    }
}

impl PoolHandle {
    pub fn new(preference: PoolPreference, preference_path: Option<PathBuf>) -> Self {
        Self::with_limits(preference, preference_path, ConnectionLimits::default())
    }

    fn with_limits(
        preference: PoolPreference,
        preference_path: Option<PathBuf>,
        limits: ConnectionLimits,
    ) -> Self {
        let ledger_path = preference_path
            .as_deref()
            .map(consensus_local_state::pool_ledger_path);
        let ledger = ledger_path
            .as_deref()
            .map(|path| {
                consensus_local_state::load_pool_ledger(path).unwrap_or_else(|error| {
                    // Starting over would forget what miners are owed, so the file is kept aside.
                    let kept = path.with_extension("json.unreadable");
                    eprintln!(
                        "mining pool: {error:#}; kept as {} and starting a new ledger",
                        kept.display()
                    );
                    let _ = std::fs::rename(path, kept);
                    PoolLedger::default()
                })
            })
            .unwrap_or_default();
        Self {
            shared: Arc::new(PoolShared {
                preference: RwLock::new(preference),
                preference_path,
                changes: watch::channel(0).0,
                status: StdMutex::default(),
                stats_status: StdMutex::default(),
                miners: StdMutex::default(),
                blocks: StdMutex::default(),
                network_difficulty: StdMutex::default(),
                ledger: StdMutex::new(ledger),
                ledger_path,
                ledger_saves: StdMutex::default(),
                ledger_dirty: AtomicBool::new(false),
                payout_error: StdMutex::default(),
                limits,
                refused_connections: AtomicU64::new(0),
            }),
        }
    }

    pub fn preference(&self) -> PoolPreference {
        *self
            .shared
            .preference
            .read()
            .expect("pool preference lock poisoned")
    }

    /// Saves and applies new settings. A new port, switch or mode rebinds the listener and drops
    /// its miners, which reconnect; a new fee applies from the next template.
    pub fn set_preference(&self, preference: PoolPreference) -> Result<()> {
        let preference = preference.validate()?;
        if let Some(path) = &self.shared.preference_path {
            consensus_local_state::save_pool(path, &preference)?;
        }
        *self
            .shared
            .preference
            .write()
            .expect("pool preference lock poisoned") = preference;
        self.shared
            .changes
            .send_modify(|generation| *generation += 1);
        Ok(())
    }

    pub fn view(&self) -> PoolView {
        let preference = self.preference();
        let status = self.status();
        let stats = self
            .shared
            .stats_status
            .lock()
            .expect("pool status page lock poisoned")
            .clone();
        let ledger = self.ledger().clone();
        let mut accounts = ledger
            .accounts
            .iter()
            .map(|(address, account)| AccountView {
                address: address.clone(),
                unpaid: account.unpaid(),
                paid: account.paid,
                expected_blocks: account
                    .sources
                    .values()
                    .fold(0.0, |total, source| total + source.luck.expected()),
                found_blocks: account
                    .sources
                    .values()
                    .map(|source| source.luck.found)
                    .sum(),
                held: account.held(),
                held_sources: account
                    .sources
                    .iter()
                    .filter(|(_, source)| source.held)
                    .map(|(name, _)| name.clone())
                    .collect(),
            })
            .collect::<Vec<_>>();
        accounts.sort_by(|left, right| {
            right
                .held_sources
                .len()
                .cmp(&left.held_sources.len())
                .then_with(|| right.unpaid.cmp(&left.unpaid))
                .then_with(|| right.paid.cmp(&left.paid))
        });
        accounts.truncate(MAX_ACCOUNT_VIEWS);
        let now = Instant::now();
        let miners = self
            .shared
            .miners
            .lock()
            .expect("pool miners lock poisoned")
            .iter()
            .map(|(id, miner)| MinerView {
                id: *id,
                worker: miner.worker.clone(),
                address: miner.address.map(|address| hex(&address)),
                user_agent: miner.user_agent.clone(),
                remote: miner.remote.ip().to_string(),
                connected_at: miner.connected_at,
                difficulty: miner.difficulty,
                accepted: miner.accepted,
                rejected: miner.rejected,
                stale: miner.stale,
                best_share: miner.best_share,
                last_share_at: miner.last_share_at,
                hashrate: miner.hashrate(now),
            })
            .collect::<Vec<_>>();
        PoolView {
            enabled: preference.enabled,
            port: preference.port,
            mode: preference.mode,
            fee_basis_points: preference.fee_basis_points,
            payout_threshold: preference.payout_threshold,
            daily_loss_limit: preference.daily_loss_limit,
            paid_last_day: ledger.sent_last_day(unix_time_secs()),
            earned_last_day: ledger.earned_last_day(unix_time_secs()),
            payouts_held: ledger.held,
            listening: status.listening.map(|address| address.to_string()),
            error: status.error,
            work_error: status.work_error,
            activation_height: chain_params().stratum_pow_height,
            network_difficulty: *self
                .shared
                .network_difficulty
                .lock()
                .expect("pool difficulty lock poisoned"),
            hashrate: miners
                .iter()
                .fold(0.0, |total, miner| total + miner.hashrate),
            max_connections: self.shared.limits.total,
            refused_connections: self.shared.refused_connections.load(Ordering::Relaxed),
            miners,
            blocks: self
                .shared
                .blocks
                .lock()
                .expect("pool blocks lock poisoned")
                .iter()
                .rev()
                .cloned()
                .collect(),
            owed: ledger.owed(),
            accounts,
            payouts: ledger.payouts.iter().rev().cloned().collect(),
            payout_error: self
                .shared
                .payout_error
                .lock()
                .expect("pool payout error lock poisoned")
                .clone(),
            stats_port: preference.stats_port,
            stats_listening: stats.listening.map(|address| address.to_string()),
            stats_error: stats.error,
        }
    }

    /// Changes whenever the settings do.
    pub(super) fn changes(&self) -> watch::Receiver<u64> {
        self.shared.changes.subscribe()
    }

    pub(super) fn set_stats_status(&self, listening: Option<SocketAddr>, error: Option<String>) {
        *self
            .shared
            .stats_status
            .lock()
            .expect("pool status page lock poisoned") = StatsStatus { listening, error };
    }

    /// The FPPS account of an address in lowercase hex. Unlike the view, it finds every one.
    pub(super) fn account(&self, address: &str) -> Option<PoolAccount> {
        self.ledger().accounts.get(address).cloned()
    }

    fn status(&self) -> ServerStatus {
        self.shared
            .status
            .lock()
            .expect("pool status lock poisoned")
            .clone()
    }

    fn update_status(&self, update: impl FnOnce(&mut ServerStatus)) {
        update(
            &mut self
                .shared
                .status
                .lock()
                .expect("pool status lock poisoned"),
        );
    }

    fn update_miner(&self, id: u64, update: impl FnOnce(&mut MinerStats)) {
        if let Some(miner) = self
            .shared
            .miners
            .lock()
            .expect("pool miners lock poisoned")
            .get_mut(&id)
        {
            update(miner);
        }
    }

    fn ledger(&self) -> std::sync::MutexGuard<'_, PoolLedger> {
        self.shared
            .ledger
            .lock()
            .expect("pool ledger lock poisoned")
    }

    /// Lets the payouts of one address in hex go on, or lifts the hold on all payouts.
    pub fn release(&self, address: Option<&str>) -> Result<()> {
        let address = address
            .map(|address| {
                parse_worker(address)
                    .filter(|(_, worker)| worker.is_empty())
                    .map(|(address, _)| address)
                    .context("an iuna address is 64 hex characters")
            })
            .transpose()?;
        if !self.ledger().release(address.as_ref()) {
            anyhow::bail!("the pool has no account for that address");
        }
        self.save_ledger(true);
        Ok(())
    }

    fn credit(&self, address: &Address, credit: u128) {
        if credit == 0 {
            return;
        }
        self.ledger().credit(address, credit);
        self.shared.ledger_dirty.store(true, Ordering::Relaxed);
    }

    /// Saves the FPPS ledger now, as when the node stops.
    pub fn save(&self) {
        self.save_ledger(true);
    }

    /// Writes the ledger when it changed, or always when `force`, as after a payout.
    fn save_ledger(&self, force: bool) {
        let _saving = self
            .shared
            .ledger_saves
            .lock()
            .expect("pool ledger save lock poisoned");
        let dirty = self.shared.ledger_dirty.swap(false, Ordering::Relaxed);
        let Some(path) = &self.shared.ledger_path else {
            return;
        };
        if !dirty && !force {
            return;
        }
        let ledger = self.ledger().clone();
        if let Err(error) = consensus_local_state::save_pool_ledger(path, &ledger) {
            self.shared.ledger_dirty.store(true, Ordering::Relaxed);
            eprintln!("mining pool: saving the ledger failed: {error:#}");
        }
    }

    fn set_payout_error(&self, error: Option<String>) {
        *self
            .shared
            .payout_error
            .lock()
            .expect("pool payout error lock poisoned") = error;
    }

    fn record_block(&self, block: FoundBlockView) {
        let mut blocks = self
            .shared
            .blocks
            .lock()
            .expect("pool blocks lock poisoned");
        blocks.push_back(block);
        while blocks.len() > MAX_FOUND_BLOCKS {
            blocks.pop_front();
        }
    }
}

/// Runs the pool until the node stops: listens while it is switched on and rebinds when its port
/// changes.
pub async fn run_pool(
    handle: PoolHandle,
    node: SharedConsensusNode,
    payout_key: PayoutKey,
    payout_wallet: PayoutWallet,
    relay: Option<ConsensusRelay>,
) {
    // What the pool owes is paid whether or not it is open now.
    let payouts = tokio::spawn(pay_out_forever(
        handle.clone(),
        node.clone(),
        payout_wallet,
        relay.clone(),
    ));
    let _payouts = AbortOnDrop(payouts);
    let mut changes = handle.shared.changes.subscribe();
    loop {
        let preference = handle.preference();
        if !preference.enabled {
            handle.update_status(|status| *status = ServerStatus::default());
            if changes.changed().await.is_err() {
                return;
            }
            continue;
        }
        let address = SocketAddr::from(([0, 0, 0, 0], preference.port));
        let listener = match TcpListener::bind(address).await {
            Ok(listener) => listener,
            Err(error) => {
                handle.update_status(|status| {
                    *status = ServerStatus {
                        error: Some(format!("cannot open port {}: {error}", preference.port)),
                        ..ServerStatus::default()
                    }
                });
                tokio::select! {
                    changed = changes.changed() => if changed.is_err() {
                        return;
                    },
                    () = tokio::time::sleep(BIND_RETRY) => {}
                }
                continue;
            }
        };
        let listening = listener.local_addr().unwrap_or(address);
        println!("mining pool: Stratum listener on {listening}");
        handle.update_status(|status| {
            *status = ServerStatus {
                listening: Some(listening),
                ..ServerStatus::default()
            }
        });
        let board = Arc::new(WorkBoard::new(
            handle.clone(),
            node.clone(),
            Arc::clone(&payout_key),
        ));
        let mut tasks = JoinSet::new();
        tasks.spawn(Arc::clone(&board).refresh_forever());
        let connections = Arc::new(ConnectionSlots::new(handle.shared.limits));
        let mut refusals = RefusalLog::default();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, remote)) = accepted else {
                        // Out of file descriptors, say; retrying at once would only spin.
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    };
                    if let Err(refusal) = connections.acquire(remote.ip()) {
                        handle.shared.refused_connections.fetch_add(1, Ordering::Relaxed);
                        if let Some(count) = refusals.record(Instant::now()) {
                            eprintln!(
                                "mining pool: refused {count} connection(s), the last from {}: {}",
                                remote.ip(),
                                refusal.message()
                            );
                        }
                        continue;
                    }
                    let _ = stream.set_nodelay(true);
                    let session = Session::new(
                        handle.clone(),
                        Arc::clone(&board),
                        relay.clone(),
                        remote,
                        Arc::clone(&connections),
                    );
                    tasks.spawn(session.serve(stream));
                }
                changed = changes.changed() => {
                    if changed.is_err() {
                        tasks.abort_all();
                        return;
                    }
                    let next = handle.preference();
                    // Another mode pays through other templates, so miners start over.
                    if next.enabled != preference.enabled
                        || next.port != preference.port
                        || next.mode != preference.mode
                    {
                        break;
                    }
                }
                Some(_) = tasks.join_next() => {}
            }
        }
        // Rebinding drops every miner; their firmware reconnects to the new port if it changed.
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        handle
            .shared
            .miners
            .lock()
            .expect("pool miners lock poisoned")
            .clear();
    }
}

/// Aborts a task when the owner goes away, as when the node stops the pool.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Saves FPPS credit as it comes in and pays every miner owed the payout threshold, until the
/// node stops.
async fn pay_out_forever(
    handle: PoolHandle,
    node: SharedConsensusNode,
    wallet: PayoutWallet,
    relay: Option<ConsensusRelay>,
) {
    let mut save = tokio::time::interval(LEDGER_SAVE);
    let mut pay = tokio::time::interval(PAYOUT_INTERVAL);
    save.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    pay.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = save.tick() => handle.save_ledger(false),
            _ = pay.tick() => pay_due(&handle, &node, &wallet, relay.as_ref()).await,
        }
    }
}

/// The Ledger fee of a payout to `recipients`: enough for the largest such transaction the wallet
/// builds, so a payout is never refused for its fee. At the relay minimum that is a few units.
fn payout_fee(recipients: usize) -> Amount {
    let outputs = recipients + 1;
    minimum_relay_fee(transaction_size(max_transaction_inputs(outputs), outputs))
}

/// One payout round. It first settles the payouts already sent, as [`settle_payouts`] says. Then it
/// pays every miner not on hold for withholding blocks and owed the
/// threshold in one Ledger transaction from the node wallet, one output each; the pool pays the
/// fee. What the daily loss limit and the wallet allow goes to the least owed first, and the rest as a
/// part to the next, so one large balance never holds up the others. A miner's credit drops by
/// what it was sent once the node accepted the transaction, and the ledger is saved at once, so a
/// restart never pays twice.
async fn pay_due(
    handle: &PoolHandle,
    node: &SharedConsensusNode,
    wallet: &PayoutWallet,
    relay: Option<&ConsensusRelay>,
) {
    let mut node = node.lock().await;
    if settle_payouts(handle, &mut node, relay) {
        handle.save_ledger(true);
    }
    let mut notes = Vec::new();
    let (all_held, held) = {
        let ledger = handle.ledger();
        let held = ledger.accounts.values().filter(|account| account.held());
        (ledger.held, held.count())
    };
    if all_held {
        notes.push(
            "all payouts are on hold: the miners together found too few blocks for their shares"
                .to_owned(),
        );
    }
    if held > 0 {
        notes.push(format!(
            "{} on hold: too few blocks found for the shares",
            miners(held, "is", "are")
        ));
    }
    if !all_held {
        notes.extend(pay_round(handle, &mut node, wallet, relay));
    }
    handle.set_payout_error((!notes.is_empty()).then(|| notes.join("; ")));
}

fn miners(count: usize, one: &str, more: &str) -> String {
    if count == 1 {
        format!("1 miner {one}")
    } else {
        format!("{count} miners {more}")
    }
}

/// Pays who is owed the threshold. Returns why it could not pay everyone.
fn pay_round(
    handle: &PoolHandle,
    node: &mut Node<ConsensusChainStore>,
    wallet: &PayoutWallet,
    relay: Option<&ConsensusRelay>,
) -> Option<String> {
    let preference = handle.preference();
    let due = handle.ledger().due(preference.payout_threshold);
    if due.is_empty() {
        return None;
    }
    let Some(wallet) = wallet() else {
        return Some(format!(
            "{} owed a payout: unlock the node wallet to pay",
            miners(due.len(), "is", "are")
        ));
    };
    let owed = due.iter().copied().collect::<HashMap<_, _>>();
    let left_today = handle
        .ledger()
        .daily_budget(preference.daily_loss_limit, unix_time_secs());
    let spendable = wallet
        .available(node.chain().tip(), &node.reserved_inputs())
        .saturating_sub(payout_fee(MAX_PAYOUT_RECIPIENTS));
    let mut batch = plan_payouts(due, left_today.min(spendable));
    // Within the budget, those beyond the limit of one transaction only wait for the next round.
    let short = batch.len() < owed.len()
        || batch
            .iter()
            .any(|(address, amount)| owed.get(address) != Some(amount));
    let mut paid_in_full = batch
        .iter()
        .filter(|(address, amount)| owed.get(address) == Some(amount))
        .count();
    let mut reason = short.then(|| {
        if left_today <= spendable {
            "the daily loss limit is reached".to_owned()
        } else {
            "insufficient available balance".to_owned()
        }
    });
    batch.truncate(MAX_PAYOUT_RECIPIENTS);
    while !batch.is_empty() {
        let outputs = batch
            .iter()
            .map(|(address, amount)| Output {
                owner: *address,
                value: *amount,
            })
            .collect::<Vec<_>>();
        match wallet.submit_payment(
            node,
            &outputs,
            payout_fee(outputs.len()),
            true,
            "This payout",
        ) {
            Ok(receipt) => {
                let transaction = node.pending_transaction(&receipt.id).cloned();
                let height = node.status().height;
                let mut ledger = handle.ledger();
                for (address, amount) in &batch {
                    ledger.record_payout(
                        address,
                        *amount,
                        receipt.fee,
                        hex(&receipt.id),
                        unix_time_secs(),
                        height,
                    );
                }
                if let Some(transaction) = &transaction {
                    ledger
                        .transactions
                        .insert(hex(&receipt.id), transaction.clone());
                }
                drop(ledger);
                // Saved before any other node hears of it, so a crash cannot forget a payout that
                // is still mined.
                handle.save_ledger(true);
                if let (Some(relay), Some(transaction)) = (relay, transaction) {
                    relay.transactions(vec![transaction]);
                }
                println!(
                    "mining pool: paid {} miner{} in {}",
                    batch.len(),
                    if batch.len() == 1 { "" } else { "s" },
                    hex(&receipt.id)
                );
                break;
            }
            Err(refused) => {
                // Too many small wallet outputs, say: the rest may still fit without the largest.
                if let Some((address, amount)) = batch.pop()
                    && owed.get(&address) == Some(&amount)
                {
                    paid_in_full -= 1;
                }
                reason = Some(format!("{refused:#}"));
            }
        }
    }
    reason.map(|reason| {
        let waiting = owed.len() - paid_in_full;
        format!(
            "{} for a payout: {reason}",
            miners(waiting, "waits", "wait")
        )
    })
}

/// Settles pending payouts against the node's chain and mempool. Returns whether any changed.
///
/// A payout is confirmed once [`PAYOUT_CONFIRMATIONS`] deep. One this node's mempool lost may still
/// be mined by a node that kept it, so paying its miners anew could pay them twice: the same
/// transaction is sent again instead. Its amounts are owed again only once another spend of one of
/// its inputs is [`PAYOUT_CONFIRMATIONS`] deep.
fn settle_payouts(
    handle: &PoolHandle,
    node: &mut Node<ConsensusChainStore>,
    relay: Option<&ConsensusRelay>,
) -> bool {
    let pending = handle.ledger().pending_transactions();
    if pending.is_empty() {
        return false;
    }
    let chain = node.chain();
    let tip_height = chain.tip().height;
    // Where each pending transaction not in the mempool was mined, walking down from the tip to a
    // margin below where the oldest of them was sent.
    let unmined = pending
        .iter()
        .filter_map(|(transaction, sent_at)| {
            let id: Hash = decode_hex(transaction)?.try_into().ok()?;
            (!node.has_pending_transaction(&id)).then_some((transaction.clone(), id, *sent_at))
        })
        .collect::<Vec<_>>();
    let Some(lowest) = unmined.iter().map(|(_, _, sent_at)| *sent_at).min() else {
        return false;
    };
    let lowest = lowest.saturating_sub(PAYOUT_SCAN_MARGIN);
    let mut mined_at = HashMap::new();
    let mut spent_at = BTreeMap::new();
    let mut hash = chain.tip_hash();
    // Only a walk that reached `lowest` can tell a transaction was never mined.
    let mut complete = false;
    while let Some(block) = chain.block(&hash) {
        let height = block.header.height;
        if height < lowest {
            complete = true;
            break;
        }
        for transaction in block
            .sidecar
            .iter()
            .flat_map(|sidecar| sidecar.transactions.iter())
        {
            mined_at.insert(transaction.id(), height);
            for input in &transaction.inputs {
                spent_at.insert(input.previous_output.clone(), height);
            }
        }
        for input in block.tickets.iter().flat_map(|ticket| &ticket.inputs) {
            spent_at.insert(input.previous_output.clone(), height);
        }
        let Some(parent) = block.header.parent else {
            complete = true;
            break;
        };
        hash = parent;
    }
    let deep = |height: &u64| tip_height + 1 - height >= PAYOUT_CONFIRMATIONS;
    let mut lost = Vec::new();
    let mut changed = false;
    let mut ledger = handle.ledger();
    for (id_hex, id, _) in unmined {
        if let Some(height) = mined_at.get(&id) {
            if deep(height) {
                ledger.confirm_payout(&id_hex);
                changed = true;
            }
            continue;
        }
        if !complete {
            continue;
        }
        // Payouts from before the ledger kept transactions cannot be sent again.
        let impossible = ledger.transactions.get(&id_hex).is_none_or(|transaction| {
            transaction
                .inputs
                .iter()
                .any(|input| spent_at.get(&input.previous_output).is_some_and(deep))
        });
        if impossible {
            eprintln!("mining pool: payout {id_hex} can no longer be mined; owed again");
            ledger.drop_payout(&id_hex);
            changed = true;
        } else {
            lost.extend(ledger.transactions.get(&id_hex).cloned());
        }
    }
    drop(ledger);
    for transaction in lost {
        // Refused while the mempool is full or another spend of its inputs is pending or recently
        // mined: the next round tries again.
        if node.resubmit_transaction(transaction.clone()).is_ok()
            && let Some(relay) = relay
        {
            relay.transactions(vec![transaction]);
        }
    }
    changed
}

/// What FPPS counts a block on `parent` with this Heartbeat payout for.
fn share_price(parent: &ConsensusState, payout: Amount) -> Amount {
    // Without a known reward nothing is owed rather than an uncapped amount.
    let next_ledger_reward = subsidy(parent.ledger_blocks, parent.minted).unwrap_or(0);
    priced_payout(payout, next_ledger_reward)
}

/// One block template for the miners of one payout key.
struct Job {
    block: HeartbeatBlock,
    /// The template's hash, which tells it from any other.
    template: Hash,
    coinbase_prefix: String,
    coinbase_suffix: String,
    previous_hash: String,
    bits: u32,
    time: u32,
    network_difficulty: f64,
    /// For FPPS, the block's capped Heartbeat payout and the node's fee then in force, which
    /// price every share of this job.
    share_value: Option<(Amount, u16)>,
    /// When its template was prepared; nobody could hash it before.
    prepared_at: Instant,
}

impl Job {
    fn new(
        block: HeartbeatBlock,
        share_value: Option<(Amount, u16)>,
        prepared_at: Instant,
    ) -> Self {
        let (prefix, suffix) = block.header.coinbase_parts();
        Self {
            coinbase_prefix: hex(&prefix),
            coinbase_suffix: hex(&suffix),
            previous_hash: stratum_previous_hash(&block.header.parent.unwrap_or_default()),
            bits: crate::consensus::compact_target(&block.header.target),
            time: block.header.timestamp as u32,
            network_difficulty: difficulty_of(&block.header.target),
            share_value,
            prepared_at,
            template: block.hash(),
            block,
        }
    }

    fn parent(&self) -> Hash {
        self.block.header.parent.unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct WorkUpdate {
    generation: u64,
    /// The tip changed, so earlier jobs can no longer make a block.
    clean: bool,
}

/// The current work per payout key, rebuilt when the tip changes and every
/// [`TEMPLATE_REFRESH`] while miners are connected.
struct WorkBoard {
    handle: PoolHandle,
    node: SharedConsensusNode,
    payout_key: PayoutKey,
    state: tokio::sync::Mutex<BoardState>,
    updates: watch::Sender<WorkUpdate>,
    /// Asks for work at once, when a miner needs some and none is prepared.
    wake: tokio::sync::Notify,
    next_extranonce: AtomicU32,
    next_session: AtomicU64,
}

/// The node's next block, prepared once under the node lock. Templates for each payout key are
/// built from it without that lock, so a miner with a new address never holds the node up.
struct PreparedWork {
    work: PreparedHeartbeat,
    timestamp: u64,
    miner_public_key: PublicKey,
    prepared_at: Instant,
}

#[derive(Default)]
struct BoardState {
    /// The parent of the prepared work, or the node's tip when there is none.
    tip: Option<Hash>,
    built_at: Option<Instant>,
    prepared: Option<Arc<PreparedWork>>,
    jobs: HashMap<Address, Arc<Job>>,
    /// Connections per payout key; a key without any is dropped at the next rebuild.
    subscribers: HashMap<Address, usize>,
}

/// After a failed preparation, a miner's request for work retries no sooner than this.
const PREPARE_RETRY: Duration = Duration::from_secs(1);

impl WorkBoard {
    fn new(handle: PoolHandle, node: SharedConsensusNode, payout_key: PayoutKey) -> Self {
        let mut seed = [0; 4];
        let _ = getrandom::getrandom(&mut seed);
        Self {
            handle,
            node,
            payout_key,
            state: tokio::sync::Mutex::default(),
            updates: watch::channel(WorkUpdate::default()).0,
            wake: tokio::sync::Notify::new(),
            next_extranonce: AtomicU32::new(u32::from_le_bytes(seed)),
            next_session: AtomicU64::new(1),
        }
    }

    async fn refresh_forever(self: Arc<Self>) {
        loop {
            let woken = tokio::select! {
                () = tokio::time::sleep(TIP_POLL) => false,
                () = self.wake.notified() => true,
            };
            let tip = self.node.lock().await.status().tip;
            let mut state = self.state.lock().await;
            state.subscribers.retain(|_, count| *count > 0);
            if state.subscribers.is_empty() {
                // Nobody mines, so nothing is prepared: that would copy the state for nothing.
                state.prepared = None;
                state.jobs.clear();
                state.built_at = None;
                self.report_idle().await;
                continue;
            }
            let elapsed = state.built_at.map(|built| built.elapsed());
            let due = state.tip != Some(tip)
                || elapsed.is_none_or(|elapsed| elapsed >= TEMPLATE_REFRESH)
                || (woken
                    && state.prepared.is_none()
                    && elapsed.is_none_or(|elapsed| elapsed >= PREPARE_RETRY));
            if !due {
                continue;
            }
            state.built_at = Some(Instant::now());
            let previous = state.tip;
            match self.prepare().await {
                Ok(prepared) => {
                    let keys = state.subscribers.keys().copied().collect::<Vec<_>>();
                    let prepared = Arc::new(prepared);
                    state.tip = Some(prepared.work.parent().tip);
                    state.jobs = keys
                        .into_iter()
                        .filter_map(|key| Some((key, self.build(&prepared, key)?)))
                        .collect();
                    state.prepared = Some(prepared);
                    let clean = state.tip != previous;
                    drop(state);
                    self.updates.send_modify(|update| {
                        update.generation += 1;
                        update.clean = clean;
                    });
                }
                Err(error) => {
                    state.tip = Some(tip);
                    state.prepared = None;
                    state.jobs.clear();
                    self.handle
                        .update_status(|status| status.work_error = Some(format!("{error:#}")));
                }
            }
        }
    }

    /// Without miners no template says how things stand, so an idle pool reads it off the chain and
    /// the wallet: what would keep the next miner from getting work.
    async fn report_idle(&self) {
        let (height, target) = {
            let node = self.node.lock().await;
            let tip = node.chain().tip();
            (tip.height + 1, expected_target(tip, tip.height + 1))
        };
        *self
            .handle
            .shared
            .network_difficulty
            .lock()
            .expect("pool difficulty lock poisoned") =
            target.ok().map(|target| difficulty_of(&target));
        let error = match (self.payout_key)() {
            Some(_) => before_activation(height),
            None => Some(NO_PAYOUT_KEY.to_owned()),
        };
        self.handle
            .update_status(|status| status.work_error = error);
    }

    /// The node's next block, if Stratum may mine it.
    async fn prepare(&self) -> Result<PreparedWork> {
        let prepared_at = Instant::now();
        let miner_public_key = (self.payout_key)().context(NO_PAYOUT_KEY)?;
        let work = self
            .node
            .lock()
            .await
            .prepare_next()
            .context("preparing pool work")?;
        let height = work.parent().height + 1;
        if let Some(error) = before_activation(height) {
            anyhow::bail!(error);
        }
        let timestamp = work.timestamp(unix_time_secs())?;
        Ok(PreparedWork {
            work,
            timestamp,
            miner_public_key,
            prepared_at,
        })
    }

    /// The template of one payout key, paying it as the pool mode and fee say now.
    fn build(&self, prepared: &PreparedWork, key: Address) -> Option<Arc<Job>> {
        let preference = self.handle.preference();
        let split = preference
            .mode
            .reward_split(key, preference.fee_basis_points);
        match prepared
            .work
            .template(prepared.timestamp, prepared.miner_public_key, split)
        {
            Ok((block, payout)) => {
                let share_value = preference.mode.pays_per_share().then_some((
                    share_price(prepared.work.parent(), payout),
                    preference.fee_basis_points,
                ));
                let job = Job::new(block, share_value, prepared.prepared_at);
                *self
                    .handle
                    .shared
                    .network_difficulty
                    .lock()
                    .expect("pool difficulty lock poisoned") = Some(job.network_difficulty);
                self.handle.update_status(|status| status.work_error = None);
                Some(Arc::new(job))
            }
            Err(error) => {
                self.handle
                    .update_status(|status| status.work_error = Some(format!("{error:#}")));
                None
            }
        }
    }

    /// The current job of `key`, built now from the prepared work for a key that has none yet.
    /// Without prepared work it asks for some; the update that follows brings the job.
    async fn job(&self, key: Address) -> Option<Arc<Job>> {
        let mut state = self.state.lock().await;
        if let Some(job) = state.jobs.get(&key) {
            return Some(Arc::clone(job));
        }
        let Some(prepared) = state.prepared.clone() else {
            self.wake.notify_one();
            return None;
        };
        let job = self.build(&prepared, key)?;
        state.jobs.insert(key, Arc::clone(&job));
        Some(job)
    }

    /// Counts a connection for `key`; refused when that would serve too many keys.
    async fn subscribe(&self, key: Address) -> bool {
        let mut state = self.state.lock().await;
        let active = state
            .subscribers
            .values()
            .filter(|count| **count > 0)
            .count();
        let count = state.subscribers.entry(key).or_default();
        if *count == 0 && active >= MAX_TEMPLATE_KEYS {
            return false;
        }
        *count += 1;
        true
    }

    async fn unsubscribe(&self, key: Address) {
        let mut state = self.state.lock().await;
        if let Some(count) = state.subscribers.get_mut(&key) {
            *count = count.saturating_sub(1);
        }
    }

    async fn current_tip(&self) -> Option<Hash> {
        self.state.lock().await.tip
    }
}

const NO_PAYOUT_KEY: &str = "create the node wallet first: the pool's share is paid to it";

/// Why the pool has no work yet when the next Heartbeat is below activation.
fn before_activation(height: u64) -> Option<String> {
    let activation = chain_params().stratum_pow_height;
    (height < activation)
        .then(|| format!("Stratum mining starts at Heartbeat {activation}; the next is {height}"))
}

/// A job as one connection was sent it, under its own ID and at the difficulty then in force.
struct SentJob {
    job: Arc<Job>,
    difficulty: f64,
}

/// Where a miner connects from, for its luck: its IPv4 address or IPv6 /64, which one host has.
fn source_name(ip: IpAddr) -> String {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => {
            let network = u128::from(ip) & !u128::from(u64::MAX);
            format!("{}/64", std::net::Ipv6Addr::from(network))
        }
    }
}

/// The extranonce, nonce and version of each share counted on one template.
type CountedShares = HashSet<(u64, u32, u32)>;

struct Session {
    handle: PoolHandle,
    board: Arc<WorkBoard>,
    relay: Option<ConsensusRelay>,
    remote: SocketAddr,
    connections: Arc<ConnectionSlots>,
    id: u64,
    extranonce1: u32,
    version_mask: u32,
    subscribed: bool,
    worker: Option<(Address, String)>,
    /// The template key this connection is counted under on the board.
    key: Option<Address>,
    difficulty: f64,
    /// Whether shares are paid by their difficulty. A miner that could change it after hashing
    /// would price each share by its luck, so then only vardiff sets it, and never for a template
    /// that exists already.
    pays_per_share: bool,
    /// The difficulty vardiff chose, and when, until a later template takes it. FPPS only.
    aimed: Option<(f64, Instant)>,
    /// The network difficulty of the last job sent; vardiff never aims above it.
    network_difficulty: f64,
    /// The difficulty the miner was last told, so it is resent only when it changes.
    announced: Option<f64>,
    jobs: VecDeque<(String, SentJob)>,
    next_job: u64,
    /// The shares already counted per template, the one sent last at the back.
    seen: VecDeque<(Hash, CountedShares)>,
    window_started: Instant,
    window_shares: u32,
    rejections_in_a_row: u32,
    /// When the last share was accepted, or when the miner got a fair chance to start.
    last_accepted: Instant,
}

impl Session {
    fn new(
        handle: PoolHandle,
        board: Arc<WorkBoard>,
        relay: Option<ConsensusRelay>,
        remote: SocketAddr,
        connections: Arc<ConnectionSlots>,
    ) -> Self {
        let id = board.next_session.fetch_add(1, Ordering::Relaxed);
        let pays_per_share = handle.preference().mode.pays_per_share();
        let extranonce1 = board.next_extranonce.fetch_add(1, Ordering::Relaxed);
        Self {
            handle,
            board,
            relay,
            remote,
            connections,
            id,
            extranonce1,
            version_mask: 0,
            subscribed: false,
            worker: None,
            key: None,
            difficulty: DEFAULT_DIFFICULTY,
            pays_per_share,
            aimed: None,
            network_difficulty: f64::INFINITY,
            announced: None,
            jobs: VecDeque::new(),
            next_job: 0,
            seen: VecDeque::new(),
            window_started: Instant::now(),
            window_shares: 0,
            rejections_in_a_row: 0,
            last_accepted: Instant::now(),
        }
    }

    async fn serve(mut self, stream: TcpStream) {
        self.handle
            .shared
            .miners
            .lock()
            .expect("pool miners lock poisoned")
            .insert(
                self.id,
                MinerStats {
                    worker: String::new(),
                    address: None,
                    user_agent: String::new(),
                    remote: self.remote,
                    connected_at: unix_time_secs(),
                    difficulty: self.difficulty,
                    accepted: 0,
                    rejected: 0,
                    stale: 0,
                    best_share: 0.0,
                    last_share_at: None,
                    window: VecDeque::new(),
                    connected: Instant::now(),
                },
            );
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::new(reader);
        let result = self.serve_lines(&mut reader, &mut writer).await;
        if let Err(error) = result {
            // Ordinary disconnects need no log line; protocol abuse is worth one.
            if !error.chain().any(|cause| cause.is::<std::io::Error>()) {
                eprintln!("mining pool: {} disconnected: {error:#}", self.remote);
            }
        }
    }

    async fn serve_lines(
        &mut self,
        reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
        writer: &mut tokio::net::tcp::OwnedWriteHalf,
    ) -> Result<()> {
        let mut updates = self.board.updates.subscribe();
        let mut line = Vec::new();
        let opened = Instant::now();
        let mut last_message = Instant::now();
        loop {
            let deadline = if self.worker.is_some() {
                last_message + IDLE_TIMEOUT
            } else {
                opened + AUTHORIZE_TIMEOUT
            };
            let review = self.window_started + Duration::from_secs_f64(RETARGET_SECS);
            tokio::select! {
                read = read_line(reader, &mut line) => {
                    if !read? {
                        return Ok(());
                    }
                    let line = std::mem::take(&mut line);
                    last_message = Instant::now();
                    let text = std::str::from_utf8(&line).context("Stratum line is not UTF-8")?;
                    if text.trim().is_empty() {
                        continue;
                    }
                    let message: Value = serde_json::from_str(text).context("decoding Stratum message")?;
                    let replies = self.handle_message(message).await;
                    for reply in replies {
                        send(writer, &reply).await?;
                    }
                    if self.rejections_in_a_row >= MAX_REJECTIONS_IN_A_ROW {
                        anyhow::bail!("{MAX_REJECTIONS_IN_A_ROW} rejected shares in a row");
                    }
                }
                changed = updates.changed() => {
                    if changed.is_err() {
                        return Ok(());
                    }
                    let update = *updates.borrow_and_update();
                    if self.worker.is_some() {
                        for message in self.new_work(update.clean).await {
                            send(writer, &message).await?;
                        }
                    }
                }
                () = tokio::time::sleep_until(review.into()), if self.worker.is_some() => {
                    for message in self.review().await? {
                        send(writer, &message).await?;
                    }
                }
                () = tokio::time::sleep_until(deadline.into()) => {
                    anyhow::bail!("no Stratum messages in time");
                }
            }
        }
    }

    async fn handle_message(&mut self, message: Value) -> Vec<Value> {
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        let params = message
            .get("params")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        match method {
            "mining.configure" => vec![reply(&id, self.configure(&params))],
            "mining.subscribe" => {
                self.subscribed = true;
                if let Some(agent) = params.first().and_then(Value::as_str) {
                    let agent = agent
                        .chars()
                        .filter(|character| !character.is_control())
                        .take(MAX_USER_AGENT_CHARS)
                        .collect::<String>();
                    self.handle
                        .update_miner(self.id, |miner| miner.user_agent = agent);
                }
                vec![reply(
                    &id,
                    json!([
                        [
                            ["mining.set_difficulty", format!("{:x}", self.id)],
                            ["mining.notify", format!("{:x}", self.id)]
                        ],
                        format!("{:08x}", self.extranonce1),
                        EXTRANONCE2_BYTES
                    ]),
                )]
            }
            "mining.authorize" => self.authorize(&id, &params).await,
            // Accepted without effect, so firmware does not stop over an error.
            "mining.suggest_difficulty" if self.pays_per_share => vec![reply(&id, json!(true))],
            "mining.suggest_difficulty" => {
                if let Some(suggested) = params.first().and_then(Value::as_f64)
                    && suggested.is_finite()
                {
                    self.difficulty = suggested.max(MIN_DIFFICULTY);
                }
                let mut replies = vec![reply(&id, json!(true))];
                // Firmware applies a difficulty with the next job, so it gets one right away.
                if self.worker.is_some() && self.window_shares == 0 {
                    replies.extend(self.new_work(false).await);
                }
                replies
            }
            "mining.extranonce.subscribe" => vec![reply(&id, json!(true))],
            "mining.submit" => match self.submit(&params).await {
                Ok(retarget) => {
                    self.rejections_in_a_row = 0;
                    let mut replies = vec![reply(&id, json!(true))];
                    if retarget {
                        replies.extend(self.new_work(false).await);
                    }
                    replies
                }
                Err(rejection) => {
                    self.rejections_in_a_row += 1;
                    vec![error_reply(&id, rejection.code(), rejection.message())]
                }
            },
            _ => vec![error_reply(&id, 20, "Unsupported method")],
        }
    }

    /// Version rolling (BIP310) is the only extension; the miner may roll BIP320's bits.
    fn configure(&mut self, params: &[Value]) -> Value {
        let extensions = params
            .first()
            .and_then(Value::as_array)
            .map(|extensions| {
                extensions
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut result = serde_json::Map::new();
        for extension in extensions {
            if extension == "version-rolling" {
                let requested = params
                    .get(1)
                    .and_then(|options| options.get("version-rolling.mask"))
                    .and_then(Value::as_str)
                    .and_then(|mask| u32::from_str_radix(mask, 16).ok())
                    .unwrap_or(u32::MAX);
                self.version_mask = requested & VERSION_ROLLING_MASK;
                result.insert("version-rolling".to_owned(), json!(true));
                result.insert(
                    "version-rolling.mask".to_owned(),
                    json!(format!("{:08x}", self.version_mask)),
                );
            } else {
                result.insert(extension.to_owned(), json!(false));
            }
        }
        Value::Object(result)
    }

    async fn authorize(&mut self, id: &Value, params: &[Value]) -> Vec<Value> {
        if !self.subscribed {
            return vec![error_reply(id, 25, "Not subscribed")];
        }
        let Some((address, worker)) = params
            .first()
            .and_then(Value::as_str)
            .and_then(parse_worker)
        else {
            return vec![error_reply(
                id,
                24,
                "Use your iuna address (64 hex characters) as user name, optionally followed by .worker",
            )];
        };
        let mode = self.handle.preference().mode;
        if mode.pays_per_share() && !self.handle.ledger().can_credit(&address) {
            return vec![error_reply(id, 24, "The pool serves too many addresses")];
        }
        let key = mode.template_key(address);
        if self.key != Some(key) {
            // A second authorize may name another address; the old one is released only once
            // the new one is counted, so a refusal leaves the connection as it was.
            if !self.board.subscribe(key).await {
                return vec![error_reply(id, 24, "The pool serves too many addresses")];
            }
            if let Some(previous) = self.key.replace(key) {
                self.board.unsubscribe(previous).await;
            }
        }
        if self.worker.is_none() {
            // It mines from now on; time spent on the handshake does not count.
            self.window_started = Instant::now();
            self.last_accepted = Instant::now();
        }
        self.worker = Some((address, worker.clone()));
        self.handle.update_miner(self.id, |miner| {
            miner.worker = worker;
            miner.address = Some(address);
        });
        let mut replies = vec![reply(id, json!(true))];
        replies.extend(self.new_work(true).await);
        replies
    }

    /// A difficulty when it changed, then the current job under a new ID.
    async fn new_work(&mut self, clean: bool) -> Vec<Value> {
        let Some(key) = self.key else {
            return Vec::new();
        };
        let Some(job) = self.board.job(key).await else {
            return Vec::new();
        };
        if clean
            || self
                .jobs
                .front()
                .is_some_and(|(_, sent)| sent.job.parent() != job.parent())
        {
            self.jobs.clear();
        }
        // Another authorize sends the same template again. Forgetting its shares then would let one
        // be paid twice, so they go only once many later templates were sent.
        let shares = match self.seen.iter().position(|(id, _)| *id == job.template) {
            Some(index) => self.seen.remove(index).map(|(_, shares)| shares),
            None => None,
        };
        self.seen
            .push_back((job.template, shares.unwrap_or_default()));
        while self.seen.len() > MAX_SEEN_TEMPLATES {
            self.seen.pop_front();
        }
        // A share above the network difficulty would hide blocks the miner found. Below
        // [`MIN_DIFFICULTY`] that is the network's: firmware that refuses it keeps its previous
        // difficulty, and every share it then sends is a block anyway.
        self.network_difficulty = job.network_difficulty;
        if let Some((aimed, at)) = self.aimed
            && at <= job.prepared_at
        {
            self.difficulty = aimed;
            self.aimed = None;
            // The window so far measured the old difficulty.
            self.window_started = Instant::now();
            self.window_shares = 0;
        }
        let difficulty = self
            .difficulty
            .max(MIN_DIFFICULTY)
            .min(job.network_difficulty);
        let mut messages = Vec::new();
        if self.announced != Some(difficulty) {
            self.announced = Some(difficulty);
            self.handle
                .update_miner(self.id, |miner| miner.difficulty = difficulty);
            messages.push(json!({
                "id": null,
                "method": "mining.set_difficulty",
                "params": [difficulty],
            }));
        }
        self.next_job += 1;
        let job_id = format!("{:x}", self.next_job);
        messages.push(json!({
            "id": null,
            "method": "mining.notify",
            "params": [
                job_id,
                job.previous_hash,
                job.coinbase_prefix,
                job.coinbase_suffix,
                [],
                format!("{:08x}", job.block.header.block_version),
                format!("{:08x}", job.bits),
                format!("{:08x}", job.time),
                clean,
            ],
        }));
        self.jobs.push_back((job_id, SentJob { job, difficulty }));
        while self.jobs.len() > MAX_JOBS_PER_CONNECTION {
            self.jobs.pop_front();
        }
        messages
    }

    /// Checks a share and submits a block when it is one. Returns whether vardiff changed the
    /// difficulty, so new work should follow the reply.
    async fn submit(&mut self, params: &[Value]) -> std::result::Result<bool, Rejection> {
        let Some((address, worker)) = self.worker.clone() else {
            return Err(Rejection::Unauthorized);
        };
        let text = |index: usize| params.get(index).and_then(Value::as_str);
        let job_id = text(1).ok_or(Rejection::Malformed)?;
        let extranonce2 = text(2)
            .and_then(decode_hex)
            .filter(|bytes| bytes.len() == EXTRANONCE2_BYTES)
            .ok_or(Rejection::Malformed)?;
        let time = text(3)
            .and_then(|value| u32::from_str_radix(value, 16).ok())
            .ok_or(Rejection::Malformed)?;
        let nonce = text(4)
            .and_then(|value| u32::from_str_radix(value, 16).ok())
            .ok_or(Rejection::Malformed)?;
        let version_bits = match text(5) {
            Some(value) => u32::from_str_radix(value, 16).map_err(|_| Rejection::Malformed)?,
            None => 0,
        };
        let Some((_, sent)) = self.jobs.iter().find(|(id, _)| id == job_id) else {
            self.count(|miner| miner.stale += 1);
            return Err(Rejection::Stale);
        };
        let job = Arc::clone(&sent.job);
        // Some firmware applies a lower difficulty to work it already has, so a share counts
        // when it meets the lower of the job's and the current one. Not in FPPS, where that would
        // reprice work already done.
        let required = match self.announced {
            Some(announced) if !self.pays_per_share => sent.difficulty.min(announced),
            _ => sent.difficulty,
        };
        if self.board.current_tip().await != Some(job.parent()) {
            self.count(|miner| miner.stale += 1);
            return Err(Rejection::Stale);
        }
        // The board learns of a new tip only at its next poll. A share it would still take
        // costs nothing in solo mode, but FPPS would pay for work on a parent already beaten.
        if job.share_value.is_some() && self.board.node.lock().await.status().tip != job.parent() {
            self.count(|miner| miner.stale += 1);
            return Err(Rejection::Stale);
        }
        if version_bits & !self.version_mask != 0 {
            self.count(|miner| miner.rejected += 1);
            return Err(Rejection::VersionBits);
        }
        // The timestamp is part of the template's checks, so the miner may not roll it.
        if time != job.time {
            self.count(|miner| miner.rejected += 1);
            return Err(Rejection::Time);
        }
        let extranonce = (u64::from(self.extranonce1) << 32)
            | u64::from(u32::from_be_bytes(
                extranonce2.try_into().map_err(|_| Rejection::Malformed)?,
            ));
        let version = (job.block.header.block_version & !self.version_mask) | version_bits;
        let mut block = job.block.clone();
        block.header.block_version = version;
        block.header.extranonce = extranonce;
        block.header.nonce = u64::from(nonce);
        let hash = block.hash();
        let share_difficulty = difficulty_of(&hash);
        // Floating point can put an exact share a hair below; one part in a million is no gift.
        if share_difficulty < required * (1.0 - 1e-6) {
            self.count(|miner| miner.rejected += 1);
            return Err(Rejection::LowDifficulty);
        }
        // Only shares that count are remembered, so the set grows no faster than the difficulty
        // allows. Jobs of one template differ only in difficulty, so they share one set.
        let Some((_, seen)) = self.seen.iter_mut().find(|(id, _)| *id == job.template) else {
            self.count(|miner| miner.stale += 1);
            return Err(Rejection::Stale);
        };
        if !seen.insert((extranonce, nonce, version)) {
            self.count(|miner| miner.rejected += 1);
            return Err(Rejection::Duplicate);
        }
        // FPPS pays the difficulty the miner was asked for, not the luck of the hash.
        let is_block = hash <= block.header.target;
        if let Some((payout, fee_basis_points)) = job.share_value {
            let source = source_name(self.remote.ip());
            if self.handle.ledger().source_held(&address, &source) {
                if is_block {
                    self.submit_block(block, &worker, address, Some(payout))
                        .await;
                }
                self.count(|miner| miner.rejected += 1);
                return Err(Rejection::Held);
            }
            self.handle.credit(
                &address,
                share_credit(required, job.network_difficulty, payout, fee_basis_points),
            );
            let newly_held = self.handle.ledger().count_work(
                &address,
                &source,
                required / job.network_difficulty,
                is_block,
            );
            if newly_held {
                eprintln!(
                    "mining pool: too few blocks for the shares, now on hold: {} from {source}",
                    hex(&address)
                );
                self.handle.save_ledger(true);
            }
        }
        let now = Instant::now();
        self.last_accepted = now;
        self.count(|miner| {
            miner.accepted += 1;
            miner.best_share = miner.best_share.max(share_difficulty);
            miner.last_share_at = Some(unix_time_secs());
            miner.window.push_back((now, required));
            while miner.window.len() > MAX_HASHRATE_SAMPLES
                || miner
                    .window
                    .front()
                    .is_some_and(|(at, _)| now.duration_since(*at) > HASHRATE_WINDOW)
            {
                miner.window.pop_front();
            }
        });
        if is_block {
            let value = job.share_value.map(|(payout, _)| payout);
            self.submit_block(block, &worker, address, value).await;
        }
        Ok(self.retarget())
    }

    /// `value` is what FPPS counts the block for; the capped price, so no inflated block that a
    /// reorg takes back can widen the daily limit much.
    async fn submit_block(
        &self,
        block: HeartbeatBlock,
        worker: &str,
        address: Address,
        value: Option<Amount>,
    ) {
        let height = block.header.height;
        let hash = block.hash();
        let submitted = self
            .board
            .node
            .lock()
            .await
            .submit_block(block.clone(), unix_time_secs());
        let result = match submitted {
            Ok(true) => {
                if let Some(value) = value {
                    self.handle.ledger().record_earning(value, unix_time_secs());
                    self.handle
                        .shared
                        .ledger_dirty
                        .store(true, Ordering::Relaxed);
                }
                if let Some(relay) = &self.relay {
                    relay.heartbeat(&block);
                }
                "accepted".to_owned()
            }
            Ok(false) => "orphaned".to_owned(),
            Err(error) => format!("{error:#}"),
        };
        println!(
            "mining pool: {} found Heartbeat {height} {}: {result}",
            if worker.is_empty() { "a miner" } else { worker },
            hex(&hash)
        );
        self.handle.record_block(FoundBlockView {
            height,
            block_hash: hex(&hash),
            worker: worker.to_owned(),
            address: hex(&address),
            found_at: unix_time_secs(),
            result,
        });
    }

    /// Re-aims the difficulty once a window is complete. Returns whether it changed.
    fn retarget(&mut self) -> bool {
        self.window_shares += 1;
        let elapsed = self.window_started.elapsed().as_secs_f64();
        if elapsed < RETARGET_SECS && self.window_shares < 30 {
            return false;
        }
        self.re_aim()
    }

    /// Looks at a miner whose window ended without a share to end it. Its difficulty comes down,
    /// or a slow miner would never find the share that lowers it. Fails when the pool needs the
    /// slot of a miner that finds nothing.
    async fn review(&mut self) -> Result<Vec<Value>> {
        let has_work = match self.key {
            Some(key) => self.board.job(key).await.is_some(),
            None => false,
        };
        if !has_work {
            // Without work it cannot find a share, which is not its fault.
            self.window_started = Instant::now();
            self.window_shares = 0;
            self.last_accepted = Instant::now();
            return Ok(Vec::new());
        }
        if self.last_accepted.elapsed() >= SHARE_TIMEOUT && self.connections.crowded() {
            anyhow::bail!(
                "no accepted share in {} minutes while the pool is over half full",
                SHARE_TIMEOUT.as_secs() / 60
            );
        }
        if self.re_aim() {
            return Ok(self.new_work(false).await);
        }
        Ok(Vec::new())
    }

    /// Aims the difficulty by the window so far and starts a new one. Returns whether it changed;
    /// in FPPS it does only with the next template.
    fn re_aim(&mut self) -> bool {
        let elapsed = self.window_started.elapsed().as_secs_f64();
        let next = vardiff(
            self.difficulty,
            self.network_difficulty,
            self.window_shares,
            elapsed,
        );
        self.window_started = Instant::now();
        self.window_shares = 0;
        let changed = next != self.difficulty;
        if self.pays_per_share {
            // One already waiting stays, or a fast miner would keep moving it past each template.
            if changed && self.aimed.is_none() {
                self.aimed = Some((next, Instant::now()));
            }
            return false;
        }
        self.difficulty = next;
        changed
    }

    fn count(&self, update: impl FnOnce(&mut MinerStats)) {
        self.handle.update_miner(self.id, update);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.connections.release(self.remote.ip());
        self.handle
            .shared
            .miners
            .lock()
            .expect("pool miners lock poisoned")
            .remove(&self.id);
        if let Some(key) = self.key {
            let board = Arc::clone(&self.board);
            // The board lock is async; a runtime is always there while sessions run.
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move { board.unsubscribe(key).await });
            }
        }
    }
}

/// Open connections, in all and per IP address, so one host cannot take every slot.
struct ConnectionSlots {
    limits: ConnectionLimits,
    per_ip: StdMutex<HashMap<IpAddr, usize>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Refusal {
    PoolFull,
    AddressFull,
}

impl Refusal {
    fn message(self) -> &'static str {
        match self {
            Self::PoolFull => "the pool is full",
            Self::AddressFull => "too many connections from that IP address",
        }
    }
}

impl ConnectionSlots {
    fn new(limits: ConnectionLimits) -> Self {
        Self {
            limits,
            per_ip: StdMutex::default(),
        }
    }

    fn acquire(&self, ip: IpAddr) -> std::result::Result<(), Refusal> {
        let mut per_ip = self.per_ip.lock().expect("pool connections lock poisoned");
        if per_ip.values().sum::<usize>() >= self.limits.total {
            return Err(Refusal::PoolFull);
        }
        if per_ip.get(&ip).copied().unwrap_or(0) >= self.limits.per_ip {
            return Err(Refusal::AddressFull);
        }
        *per_ip.entry(ip).or_default() += 1;
        Ok(())
    }

    /// More than half the slots are taken.
    fn crowded(&self) -> bool {
        let per_ip = self.per_ip.lock().expect("pool connections lock poisoned");
        per_ip.values().sum::<usize>() * 2 > self.limits.total
    }

    fn release(&self, ip: IpAddr) {
        let mut per_ip = self.per_ip.lock().expect("pool connections lock poisoned");
        if let Some(count) = per_ip.get_mut(&ip) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                per_ip.remove(&ip);
            }
        }
    }
}

/// Counts refused connections between log lines, so a flood of them cannot flood the log.
#[derive(Default)]
struct RefusalLog {
    unlogged: u64,
    logged_at: Option<Instant>,
}

impl RefusalLog {
    /// The refusals since the last log line when it is time for another.
    fn record(&mut self, now: Instant) -> Option<u64> {
        self.unlogged += 1;
        if self
            .logged_at
            .is_some_and(|at| now.duration_since(at) < REFUSAL_LOG)
        {
            return None;
        }
        self.logged_at = Some(now);
        Some(std::mem::take(&mut self.unlogged))
    }
}

#[derive(Debug)]
enum Rejection {
    Malformed,
    Unauthorized,
    Stale,
    Duplicate,
    LowDifficulty,
    VersionBits,
    Time,
    Held,
}

impl Rejection {
    /// The codes pools commonly use, which firmware shows.
    fn code(&self) -> i64 {
        match self {
            Self::Stale => 21,
            Self::Duplicate => 22,
            Self::LowDifficulty => 23,
            Self::Unauthorized => 24,
            Self::Malformed | Self::VersionBits | Self::Time | Self::Held => 20,
        }
    }

    fn message(&self) -> &'static str {
        match self {
            Self::Malformed => "Malformed share",
            Self::Unauthorized => "Unauthorized worker",
            Self::Stale => "Job not found (stale)",
            Self::Duplicate => "Duplicate share",
            Self::LowDifficulty => "Low difficulty share",
            Self::VersionBits => "Version bits outside the negotiated mask",
            Self::Time => "ntime must stay as sent",
            Self::Held => "On hold: too few blocks found, ask the pool operator",
        }
    }
}

fn reply(id: &Value, result: Value) -> Value {
    json!({ "id": id, "result": result, "error": null })
}

fn error_reply(id: &Value, code: i64, message: &str) -> Value {
    json!({ "id": id, "result": null, "error": [code, message, null] })
}

async fn send(writer: &mut (impl AsyncWrite + Unpin), message: &Value) -> Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    tokio::time::timeout(WRITE_TIMEOUT, writer.write_all(&line))
        .await
        .context("Stratum write timed out")?
        .context("writing Stratum message")
}

/// Reads until `line` holds one whole line of at most [`MAX_LINE_BYTES`], without its end.
/// `Ok(false)` at end of stream. Cancel-safe: it runs in a `select!`, so a partial line stays in
/// `line` for the next call, and the caller takes the line only once this returns `Ok(true)`.
async fn read_line(
    reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
    line: &mut Vec<u8>,
) -> Result<bool> {
    loop {
        // `fill_buf` is cancel-safe, and nothing below awaits, so bytes move from the reader to
        // `line` whole or not at all.
        let available = reader.fill_buf().await.context("reading Stratum line")?;
        if available.is_empty() {
            return Ok(false);
        }
        let (taken, done) = match available.iter().position(|byte| *byte == b'\n') {
            Some(end) => (end + 1, true),
            None => (available.len(), false),
        };
        line.extend_from_slice(&available[..taken]);
        reader.consume(taken);
        if line.len() > MAX_LINE_BYTES {
            anyhow::bail!("Stratum line exceeds {MAX_LINE_BYTES} bytes");
        }
        if done {
            while line
                .last()
                .is_some_and(|byte| matches!(byte, b'\n' | b'\r'))
            {
                line.pop();
            }
            return Ok(true);
        }
    }
}

/// The difficulty that aims `shares` in `elapsed` seconds at one share per
/// [`TARGET_SHARE_SECS`]: at most fourfold either way, never below [`MIN_DIFFICULTY`] and never
/// above the network difficulty. Above it a fast miner would push the difficulty out of reach, and
/// the way back would take one window per factor four. Small corrections are skipped.
fn vardiff(difficulty: f64, network_difficulty: f64, shares: u32, elapsed: f64) -> f64 {
    let ceiling = network_difficulty.max(MIN_DIFFICULTY);
    let current = difficulty.clamp(MIN_DIFFICULTY, ceiling);
    let observed = elapsed / f64::from(shares.max(1));
    let factor = (TARGET_SHARE_SECS / observed).clamp(0.25, 4.0);
    if (0.7..=1.4).contains(&factor) {
        return current;
    }
    (current * factor).clamp(MIN_DIFFICULTY, ceiling)
}

/// Stratum sends the previous hash as the header's bytes with each 4-byte word reversed.
pub fn stratum_previous_hash(parent: &Hash) -> String {
    let mut internal = *parent;
    internal.reverse();
    let mut words = [0; 32];
    for (word, chunk) in words.chunks_mut(4).zip(internal.chunks(4)) {
        word.copy_from_slice(chunk);
        word.reverse();
    }
    hex(&words)
}

/// The Stratum difficulty of a hash or target in display order: difficulty 1 over its value.
pub fn difficulty_of(value: &Hash) -> f64 {
    let number = value
        .iter()
        .fold(0.0_f64, |total, byte| total * 256.0 + f64::from(*byte));
    if number == 0.0 {
        return f64::INFINITY;
    }
    DIFFICULTY_ONE / number
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(text.get(index..index + 2)?, 16).ok())
        .collect()
}

fn unix_time_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

const _: () = assert!(EXTRANONCE1_BYTES + EXTRANONCE2_BYTES == 8);

/// A closed pool with two connections of `address`, one that has not authorized, a refused block
/// and FPPS credit, for the status page's tests.
#[cfg(test)]
pub(super) fn test_pool(address: Address, credit: u128) -> PoolHandle {
    let handle = PoolHandle::default();
    let connection = |address: Option<Address>, accepted, last_share_at| MinerStats {
        worker: "garage".to_owned(),
        address,
        user_agent: "secret-device".to_owned(),
        remote: "203.0.113.9:4000".parse().unwrap(),
        connected_at: 1,
        difficulty: 1.0,
        accepted,
        rejected: 0,
        stale: 0,
        best_share: 1.0,
        last_share_at,
        window: VecDeque::new(),
        connected: Instant::now(),
    };
    handle.shared.miners.lock().unwrap().extend([
        (1, connection(Some(address), 2, Some(20))),
        (2, connection(Some(address), 3, Some(10))),
        (3, connection(None, 0, None)),
    ]);
    handle.record_block(FoundBlockView {
        height: 9,
        block_hash: "cd".repeat(32),
        worker: "garage".to_owned(),
        address: hex(&address),
        found_at: 30,
        result: "database path /home/operator".to_owned(),
    });
    handle.set_payout_error(Some("database path".to_owned()));
    handle.credit(&address, credit);
    handle
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpStream,
        sync::Mutex,
    };

    use super::*;
    use crate::{
        adapters::consensus_store::ConsensusChainStore,
        app::{
            consensus_node::Node,
            pool_policy::{CREDIT_PER_UNIT, DEFAULT_PAYOUT_THRESHOLD, PayoutStatus},
            wallet_commands::TicketParameters,
        },
        consensus::{
            INITIAL_LEDGER_SUBSIDY, RewardShare, UNITS_PER_IUNA, address_from_public_key,
            block_payouts, minimum_ticket_budget,
        },
    };

    const POOL_KEY: PublicKey = [14; 32];
    const MINER: Address = [0x5a; 32];
    /// The secret key of the test genesis output's owner.
    const GENESIS_SEED: [u8; 32] = [
        0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c,
        0xc4, 0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae,
        0x7f, 0x60,
    ];

    /// A Stratum client that builds its header the way mining firmware does, from the notify
    /// fields alone, so a byte-order mistake on either side shows.
    struct Miner {
        reader: BufReader<tokio::net::tcp::OwnedReadHalf>,
        writer: tokio::net::tcp::OwnedWriteHalf,
        next_id: u64,
        extranonce1: Vec<u8>,
        mask: u32,
        difficulty: Option<f64>,
        job: Option<Vec<Value>>,
    }

    impl Miner {
        async fn connect(address: SocketAddr) -> Self {
            let stream = TcpStream::connect(address).await.unwrap();
            let (reader, writer) = stream.into_split();
            Self {
                reader: BufReader::new(reader),
                writer,
                next_id: 0,
                extranonce1: Vec::new(),
                mask: 0,
                difficulty: None,
                job: None,
            }
        }

        async fn call(&mut self, method: &str, params: Value) -> Value {
            self.next_id += 1;
            let id = self.next_id;
            let line = json!({ "id": id, "method": method, "params": params }).to_string();
            self.writer
                .write_all(format!("{line}\n").as_bytes())
                .await
                .unwrap();
            loop {
                let message = self.receive().await;
                if message["id"] == json!(id) {
                    return message;
                }
            }
        }

        /// Reads one message and keeps what notifications say.
        async fn receive(&mut self) -> Value {
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(20), self.reader.read_line(&mut line))
                .await
                .expect("pool answers in time")
                .unwrap();
            let message: Value = serde_json::from_str(&line).unwrap();
            match message["method"].as_str() {
                Some("mining.set_difficulty") => {
                    self.difficulty = message["params"][0].as_f64();
                }
                Some("mining.notify") => {
                    self.job = Some(message["params"].as_array().unwrap().clone());
                }
                _ => {}
            }
            message
        }

        async fn handshake(&mut self, user: &str) {
            let configured = self
                .call(
                    "mining.configure",
                    json!([["version-rolling"], {"version-rolling.mask": "ffffffff"}]),
                )
                .await;
            assert_eq!(configured["result"]["version-rolling"], json!(true));
            self.mask = u32::from_str_radix(
                configured["result"]["version-rolling.mask"]
                    .as_str()
                    .unwrap(),
                16,
            )
            .unwrap();
            assert_eq!(self.mask, VERSION_ROLLING_MASK);
            let subscribed = self
                .call("mining.subscribe", json!(["bitaxe/BM1370/v2.9.0"]))
                .await;
            self.extranonce1 = decode_hex(subscribed["result"][1].as_str().unwrap()).unwrap();
            assert_eq!(self.extranonce1.len(), EXTRANONCE1_BYTES);
            assert_eq!(subscribed["result"][2], json!(EXTRANONCE2_BYTES));
            let authorized = self.call("mining.authorize", json!([user, "x"])).await;
            assert_eq!(authorized["result"], json!(true), "{authorized}");
            while self.job.is_none() {
                self.receive().await;
            }
        }

        /// Searches the current job for a header at or below its `nBits` target, which rounds
        /// down and is therefore also below the exact one.
        fn solve(&self, rolled: u32) -> (String, Value) {
            let job = self.job.as_ref().unwrap();
            let field = |index: usize| job[index].as_str().unwrap();
            let words = decode_hex(field(1)).unwrap();
            let previous = words
                .chunks(4)
                .flat_map(|word| word.iter().rev().copied())
                .collect::<Vec<_>>();
            let version = u32::from_str_radix(field(5), 16).unwrap();
            let bits = u32::from_str_radix(field(6), 16).unwrap();
            let time = u32::from_str_radix(field(7), 16).unwrap();
            let exponent = bits >> 24;
            let mut target = [0u8; 32];
            for (offset, byte) in (bits & 0x00ff_ffff).to_be_bytes()[1..].iter().enumerate() {
                target[32 - exponent as usize + offset] = *byte;
            }
            let version = (version & !self.mask) | (rolled & self.mask);
            for counter in 0u32.. {
                let extranonce2 = counter.to_le_bytes();
                let mut coinbase = decode_hex(field(2)).unwrap();
                coinbase.extend_from_slice(&self.extranonce1);
                coinbase.extend_from_slice(&extranonce2);
                coinbase.extend(decode_hex(field(3)).unwrap());
                let merkle_root = Sha256::digest(Sha256::digest(&coinbase));
                for nonce in 0u32..1 << 16 {
                    let mut header = Vec::with_capacity(80);
                    header.extend_from_slice(&version.to_le_bytes());
                    header.extend_from_slice(&previous);
                    header.extend_from_slice(&merkle_root);
                    header.extend_from_slice(&time.to_le_bytes());
                    header.extend_from_slice(&bits.to_le_bytes());
                    header.extend_from_slice(&nonce.to_le_bytes());
                    let mut hash: [u8; 32] = Sha256::digest(Sha256::digest(&header)).into();
                    hash.reverse();
                    if hash <= target {
                        return (
                            hex(&hash),
                            json!([
                                "worker",
                                field(0),
                                hex(&extranonce2),
                                format!("{time:08x}"),
                                format!("{nonce:08x}"),
                                format!("{:08x}", version & self.mask),
                            ]),
                        );
                    }
                }
            }
            unreachable!()
        }
    }

    async fn pool_on_stratum_heights(
        fee_basis_points: u16,
    ) -> (PoolHandle, SharedConsensusNode, tempfile::TempDir) {
        pool_in_mode(PoolMode::Solo, fee_basis_points, None).await
    }

    async fn pool_in_mode(
        mode: PoolMode,
        fee_basis_points: u16,
        wallet: Option<Arc<Wallet>>,
    ) -> (PoolHandle, SharedConsensusNode, tempfile::TempDir) {
        pool_with_limits(mode, fee_basis_points, wallet, ConnectionLimits::default()).await
    }

    async fn pool_with_limits(
        mode: PoolMode,
        fee_basis_points: u16,
        wallet: Option<Arc<Wallet>>,
        limits: ConnectionLimits,
    ) -> (PoolHandle, SharedConsensusNode, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let node =
            Node::open(ConsensusChainStore::open(directory.path().join("chain.sqlite3")).unwrap())
                .unwrap();
        let node = Arc::new(Mutex::new(node));
        // Below activation the pool has no work to give.
        while node.lock().await.status().height + 1 < chain_params().stratum_pow_height {
            let mut node = node.lock().await;
            let prepared = node.prepare_next().unwrap();
            let timestamp = prepared.timestamp(unix_time_secs()).unwrap();
            let block = prepared.mine(timestamp, [3; 32]).unwrap();
            assert!(node.submit_block(block, timestamp).unwrap());
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let handle = PoolHandle::with_limits(
            PoolPreference {
                enabled: true,
                port,
                mode,
                fee_basis_points,
                payout_threshold: DEFAULT_PAYOUT_THRESHOLD,
                daily_loss_limit: None,
                stats_port: None,
            },
            Some(directory.path().join("pool.json")),
            limits,
        );
        tokio::spawn(run_pool(
            handle.clone(),
            Arc::clone(&node),
            Arc::new(|| Some(POOL_KEY)),
            Arc::new(move || wallet.clone()),
            None,
        ));
        for _ in 0..100 {
            if handle.view().listening.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        (handle, node, directory)
    }

    fn pool_address(handle: &PoolHandle) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], handle.preference().port))
    }

    #[tokio::test]
    async fn an_idle_pool_reports_the_chain_and_not_its_last_miner() {
        let (handle, _node, _directory) = pool_on_stratum_heights(0).await;
        handle.update_status(|status| status.work_error = Some("an old error".to_owned()));
        for _ in 0..100 {
            let view = handle.view();
            if view.work_error.is_none() && view.network_difficulty.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let view = handle.view();
        assert_eq!(view.work_error, None);
        assert!(view.network_difficulty.unwrap() > 0.0);

        let activation = chain_params().stratum_pow_height;
        assert!(
            before_activation(activation - 1)
                .unwrap()
                .contains("starts at")
        );
        assert_eq!(before_activation(activation), None);
    }

    #[tokio::test]
    async fn an_idle_pool_without_a_node_wallet_says_so() {
        let (handle, node, _directory) = pool_on_stratum_heights(0).await;
        let handle = PoolHandle::new(handle.preference(), None);
        WorkBoard::new(handle.clone(), node, Arc::new(|| None))
            .report_idle()
            .await;
        assert_eq!(handle.view().work_error.as_deref(), Some(NO_PAYOUT_KEY));
    }

    #[tokio::test]
    async fn the_pool_and_its_status_page_can_swap_ports() {
        let (handle, _node, _directory) = pool_on_stratum_heights(0).await;
        let page = tokio::spawn(crate::adapters::pool_stats::run_pool_stats(handle.clone()));
        let first = handle.preference().port;
        let second = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        for (port, stats_port) in [(first, second), (second, first)] {
            handle
                .set_preference(PoolPreference {
                    port,
                    stats_port: Some(stats_port),
                    ..handle.preference()
                })
                .unwrap();
            let on = |port: u16| Some(format!("0.0.0.0:{port}"));
            let moved = async {
                loop {
                    let view = handle.view();
                    if view.listening == on(port) && view.stats_listening == on(stats_port) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(15), moved)
                .await
                .unwrap();
        }
        page.abort();
    }

    #[tokio::test]
    async fn a_firmware_style_miner_finds_a_block_that_pays_it_less_the_fee() {
        let (handle, node, _directory) = pool_on_stratum_heights(250).await;
        let mut miner = Miner::connect(pool_address(&handle)).await;
        miner.handshake(&format!("{}.bitaxe", hex(&MINER))).await;
        // The network target is far easier than difficulty 1 in tests, and shares follow it.
        assert!(miner.difficulty.unwrap() < 1.0);

        let height = node.lock().await.status().height;
        let (hash, params) = miner.solve(0x0000_6000);
        let accepted = miner.call("mining.submit", params.clone()).await;
        assert_eq!(accepted["result"], json!(true), "{accepted}");

        let node_guard = node.lock().await;
        let status = node_guard.status();
        assert_eq!(status.height, height + 1);
        assert_eq!(hex(&status.tip), hash);
        let tip = node_guard.chain().block(&status.tip).unwrap();
        assert_eq!(tip.header.miner_public_key, POOL_KEY);
        assert_eq!(tip.header.block_version, 0x2000_6000);
        assert_eq!(
            tip.header.reward_split,
            [RewardShare {
                address: MINER,
                basis_points: 9_750
            }]
        );
        drop(node_guard);
        let view = handle.view();
        assert_eq!(view.blocks.len(), 1);
        assert_eq!(view.blocks[0].result, "accepted");
        assert_eq!(view.blocks[0].worker, "bitaxe");
        assert_eq!(view.miners.len(), 1);
        assert_eq!(view.miners[0].accepted, 1);
        assert_ne!(address_from_public_key(&POOL_KEY), MINER);
        // The miner's address is now used, so its wallet hands out a fresh one.
        assert!(node.lock().await.address_used(&MINER));

        // The same share again, and work from before the new tip, are both refused.
        let again = miner.call("mining.submit", params).await;
        assert!(again["error"].is_array(), "{again}");
        let mut stale = miner.solve(0).1;
        stale[1] = json!("0");
        let refused = miner.call("mining.submit", stale).await;
        assert_eq!(refused["error"][0], json!(21), "{refused}");
    }

    #[tokio::test]
    async fn fpps_miners_mine_the_nodes_block_and_earn_each_share_less_the_fee() {
        let wallet = Arc::new(Wallet::from_seed(GENESIS_SEED));
        let (handle, node, directory) = pool_in_mode(PoolMode::Fpps, 250, None).await;
        // A pending ticket's inclusion fee gives the block a Heartbeat payout to share.
        wallet
            .submit_ticket(
                &mut *node.lock().await,
                TicketParameters {
                    budget: minimum_ticket_budget(1, INITIAL_LEDGER_SUBSIDY).unwrap(),
                    duration: 1,
                    fee: 40_000,
                    mining_public_key: [9; 32],
                    lottery_seed: [1; 32],
                },
            )
            .unwrap();
        let parent = node.lock().await.chain().tip().clone();
        let mut miner = Miner::connect(pool_address(&handle)).await;
        miner.handshake(&format!("{}.bitaxe", hex(&MINER))).await;
        let (hash, params) = miner.solve(0);
        let accepted = miner.call("mining.submit", params).await;
        assert_eq!(accepted["result"], json!(true), "{accepted}");

        let node_guard = node.lock().await;
        let status = node_guard.status();
        assert_eq!(hex(&status.tip), hash);
        let tip = node_guard.chain().block(&status.tip).unwrap();
        // The block pays the node all of it.
        assert_eq!(tip.header.miner_public_key, POOL_KEY);
        assert!(tip.header.reward_split.is_empty());
        assert_eq!(tip.header.parent, Some(parent.tip));
        let payout = block_payouts(&parent, tip)
            .unwrap()
            .heartbeat_total()
            .unwrap();
        drop(node_guard);
        assert!(payout >= 40_000, "{payout}");

        // At test difficulty every share is a block, so it earns the whole payout less the fee.
        let view = handle.view();
        assert_eq!(view.mode, PoolMode::Fpps);
        assert_eq!(view.accounts.len(), 1);
        assert_eq!(view.accounts[0].address, hex(&MINER));
        assert_eq!(view.accounts[0].unpaid, payout * 9_750 / 10_000);
        assert_eq!(view.owed, view.accounts[0].unpaid);
        assert_eq!(view.earned_last_day, payout);
        assert_eq!(view.accounts[0].found_blocks, 1);
        assert!((view.accounts[0].expected_blocks - 1.0).abs() < 1e-6);

        // The credit is saved, and a new pool on the same data directory still owes it.
        handle.save_ledger(false);
        let reopened = PoolHandle::new(
            handle.preference(),
            Some(directory.path().join("pool.json")),
        );
        assert_eq!(reopened.view().owed, view.owed);
    }

    #[tokio::test]
    async fn fpps_pays_owed_miners_from_the_unlocked_wallet_in_one_transaction() {
        let (handle, node, _directory) = pool_on_stratum_heights(0).await;
        handle
            .set_preference(PoolPreference {
                enabled: false,
                payout_threshold: UNITS_PER_IUNA / 10,
                ..handle.preference()
            })
            .unwrap();
        // The test genesis output holds 1 IUNA, which is all the wallet has: it cannot pay the
        // three together, so the most owed gets a part and the other two all of it.
        let (large, second, short) = ([0x6b; 32], [0x7c; 32], [0x8d; 32]);
        let units = |amount: Amount| u128::from(amount) * CREDIT_PER_UNIT;
        handle.credit(&large, units(UNITS_PER_IUNA * 7 / 10));
        handle.credit(&MINER, units(UNITS_PER_IUNA / 5) + 7);
        handle.credit(&second, units(UNITS_PER_IUNA * 3 / 20));
        handle.credit(&short, units(UNITS_PER_IUNA / 10) - 1);

        // Locked, nothing is paid and the operator is told why.
        let locked: PayoutWallet = Arc::new(|| None);
        pay_due(&handle, &node, &locked, None).await;
        let view = handle.view();
        assert!(view.payouts.is_empty());
        assert!(
            view.payout_error.as_deref().unwrap().contains("unlock"),
            "{:?}",
            view.payout_error
        );

        let wallet = Arc::new(Wallet::from_seed(GENESIS_SEED));
        let unlocked: PayoutWallet = Arc::new(move || Some(Arc::clone(&wallet)));
        pay_due(&handle, &node, &unlocked, None).await;
        let view = handle.view();
        assert!(
            view.payout_error
                .as_deref()
                .unwrap()
                .starts_with("1 miner waits for a payout"),
            "{:?}",
            view.payout_error
        );
        assert_eq!(view.payouts.len(), 3);
        assert_eq!(view.payouts[0].transaction, view.payouts[1].transaction);
        let part = UNITS_PER_IUNA * 13 / 20 - payout_fee(MAX_PAYOUT_RECIPIENTS);
        assert_eq!(handle.ledger().accounts[&hex(&large)].paid, part);
        assert!(
            view.payouts
                .iter()
                .all(|payout| payout.status == PayoutStatus::Pending
                    && payout.fee == payout_fee(3))
        );
        let paid = handle.ledger().accounts[&hex(&MINER)].clone();
        assert_eq!((paid.credit, paid.paid), (7, UNITS_PER_IUNA / 5));
        // The rest of the most owed waits, and the one just short of the threshold too.
        assert_eq!(
            view.owed,
            UNITS_PER_IUNA * 7 / 10 - part + UNITS_PER_IUNA / 10 - 1
        );
        let transaction_id: Hash = decode_hex(&view.payouts[0].transaction)
            .unwrap()
            .try_into()
            .unwrap();
        let transaction = node
            .lock()
            .await
            .pending_transaction(&transaction_id)
            .cloned()
            .unwrap();
        for (address, amount) in [
            (MINER, UNITS_PER_IUNA / 5),
            (second, UNITS_PER_IUNA * 3 / 20),
        ] {
            assert!(
                transaction
                    .outputs
                    .iter()
                    .any(|output| output.owner == address && output.value == amount)
            );
        }

        // Paid miners are not paid again while their payout is pending.
        pay_due(&handle, &node, &unlocked, None).await;
        assert_eq!(handle.view().payouts.len(), 3);
    }

    #[tokio::test]
    async fn a_payout_that_left_the_mempool_unmined_is_owed_again() {
        let (handle, node, _directory) = pool_on_stratum_heights(0).await;
        let height = node.lock().await.status().height;
        handle.credit(&MINER, 5 * CREDIT_PER_UNIT);
        handle
            .ledger()
            .record_payout(&MINER, 5, 1, "ee".repeat(32), 0, height);
        assert_eq!(handle.view().owed, 0);
        let locked: PayoutWallet = Arc::new(|| None);
        pay_due(&handle, &node, &locked, None).await;
        let view = handle.view();
        assert_eq!(view.owed, 5);
        assert_eq!(view.payouts[0].status, PayoutStatus::Dropped);
        assert_eq!(handle.ledger().accounts[&hex(&MINER)].paid, 0);
    }

    #[tokio::test]
    async fn shares_with_foreign_version_bits_or_a_rolled_time_are_refused() {
        let (handle, _node, _directory) = pool_on_stratum_heights(0).await;
        let mut miner = Miner::connect(pool_address(&handle)).await;
        miner.handshake(&hex(&MINER)).await;
        let (_, params) = miner.solve(0);
        let mut foreign = params.clone();
        foreign[5] = json!("00000001");
        let refused = miner.call("mining.submit", foreign).await;
        assert_eq!(
            refused["error"][1],
            json!("Version bits outside the negotiated mask")
        );
        let mut rolled = params.clone();
        let time = u32::from_str_radix(params[3].as_str().unwrap(), 16).unwrap();
        rolled[3] = json!(format!("{:08x}", time + 1));
        let refused = miner.call("mining.submit", rolled).await;
        assert_eq!(refused["error"][1], json!("ntime must stay as sent"));
        let mut short = params;
        short[2] = json!("00");
        let refused = miner.call("mining.submit", short).await;
        assert_eq!(refused["error"][1], json!("Malformed share"));
    }

    #[tokio::test]
    async fn a_user_name_that_is_not_an_address_is_refused() {
        let (handle, _node, _directory) = pool_on_stratum_heights(0).await;
        let mut miner = Miner::connect(pool_address(&handle)).await;
        miner.call("mining.subscribe", json!([])).await;
        let refused = miner
            .call(
                "mining.authorize",
                json!(["bc1qexampleaddress.worker", "x"]),
            )
            .await;
        assert_eq!(refused["error"][0], json!(24));
        assert!(miner.job.is_none());
    }

    #[test]
    fn slots_are_limited_in_all_and_per_address() {
        let slots = ConnectionSlots::new(ConnectionLimits {
            total: 4,
            per_ip: 2,
        });
        let ip = |last| IpAddr::from([192, 0, 2, last]);
        assert_eq!(slots.acquire(ip(1)), Ok(()));
        assert_eq!(slots.acquire(ip(1)), Ok(()));
        assert_eq!(slots.acquire(ip(1)), Err(Refusal::AddressFull));
        assert!(!slots.crowded());
        assert_eq!(slots.acquire(ip(2)), Ok(()));
        assert!(slots.crowded());
        assert_eq!(slots.acquire(ip(3)), Ok(()));
        assert_eq!(slots.acquire(ip(4)), Err(Refusal::PoolFull));
        slots.release(ip(1));
        assert_eq!(slots.acquire(ip(4)), Ok(()));
        // Refused addresses leave nothing behind.
        assert_eq!(slots.per_ip.lock().unwrap().len(), 4);
    }

    #[test]
    fn refusals_are_logged_once_a_minute_with_their_count() {
        let mut log = RefusalLog::default();
        let start = Instant::now();
        assert_eq!(log.record(start), Some(1));
        assert_eq!(log.record(start + Duration::from_secs(1)), None);
        assert_eq!(log.record(start + Duration::from_secs(59)), None);
        assert_eq!(log.record(start + REFUSAL_LOG), Some(3));
    }

    #[tokio::test]
    async fn a_connection_over_the_limit_is_closed_and_counted() {
        let limits = ConnectionLimits {
            total: 8,
            per_ip: 1,
        };
        let (handle, _node, _directory) = pool_with_limits(PoolMode::Fpps, 150, None, limits).await;
        let mut first = Miner::connect(pool_address(&handle)).await;
        first.handshake(&hex(&MINER)).await;
        let mut second = Miner::connect(pool_address(&handle)).await;
        let mut line = String::new();
        let read =
            tokio::time::timeout(Duration::from_secs(20), second.reader.read_line(&mut line))
                .await
                .expect("the pool closes it at once");
        assert!(matches!(read, Ok(0) | Err(_)), "{line}");
        let view = handle.view();
        assert_eq!(view.refused_connections, 1);
        assert_eq!(view.max_connections, 8);
        assert_eq!(view.miners.len(), 1);
    }

    #[tokio::test]
    async fn a_silent_miner_gets_easier_shares_and_loses_its_slot_only_in_a_crowd() {
        let (handle, node, _directory) = pool_on_stratum_heights(150).await;
        let board = Arc::new(WorkBoard::new(
            handle.clone(),
            node,
            Arc::new(|| Some(POOL_KEY)),
        ));
        let _refresh = AbortOnDrop(tokio::spawn(Arc::clone(&board).refresh_forever()));
        let slots = Arc::new(ConnectionSlots::new(ConnectionLimits {
            total: 2,
            per_ip: 2,
        }));
        let remote = SocketAddr::from(([192, 0, 2, 1], 1));
        slots.acquire(remote.ip()).unwrap();
        let mut session = Session::new(handle, board, None, remote, Arc::clone(&slots));
        session
            .handle_message(json!({ "id": 1, "method": "mining.subscribe", "params": [] }))
            .await;
        session
            .handle_message(json!({
                "id": 2, "method": "mining.authorize", "params": [hex(&MINER), "x"]
            }))
            .await;
        let long_ago = Instant::now()
            .checked_sub(SHARE_TIMEOUT + Duration::from_secs(1))
            .unwrap();

        // Without work the clock starts over instead of running out.
        slots.acquire(remote.ip()).unwrap();
        let key = session.key.replace([0x77; 32]);
        session.board.state.lock().await.prepared = None;
        session.last_accepted = long_ago;
        assert!(session.review().await.unwrap().is_empty());
        assert!(session.last_accepted.elapsed() < SHARE_TIMEOUT);
        assert_eq!(session.difficulty, DEFAULT_DIFFICULTY);
        session.key = key;
        slots.release(remote.ip());
        for _ in 0..200 {
            if session.board.job(MINER).await.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(session.board.job(MINER).await.is_some());

        // A quiet minute lowers the difficulty and sends the job again.
        session.network_difficulty = 1e9;
        session.window_started = Instant::now().checked_sub(Duration::from_secs(60)).unwrap();
        let messages = session.review().await.unwrap();
        assert_eq!(session.difficulty, DEFAULT_DIFFICULTY / 4.0);
        assert_eq!(messages.last().unwrap()["method"], "mining.notify");
        assert_eq!(messages.last().unwrap()["params"][8], json!(false));

        // A miner that finds nothing keeps its slot while there is room, not in a crowd.
        session.last_accepted = long_ago;
        assert!(session.review().await.is_ok());
        slots.acquire(remote.ip()).unwrap();
        assert!(session.review().await.is_err());
        session.last_accepted = Instant::now();
        assert!(session.review().await.is_ok());
    }

    /// `cargo test --release --lib full_pool -- --ignored --nocapture` measures a full pool: how
    /// long shares wait for an answer at twenty times the rate vardiff aims at, and how long a new
    /// tip takes to reach every miner.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "load test"]
    async fn a_full_pool_answers_shares_and_spreads_new_work_in_time() {
        const ROUNDS: usize = 20;
        crate::adapters::http_listener::raise_open_file_limit();
        let limits = ConnectionLimits {
            total: MAX_POOL_CONNECTIONS,
            per_ip: MAX_POOL_CONNECTIONS,
        };
        let (handle, node, _directory) = pool_with_limits(PoolMode::Fpps, 150, None, limits).await;
        let address = pool_address(&handle);
        let started = Instant::now();
        // In groups: all at once overflows the accept queue of macOS, which holds 128 and resets
        // the rest.
        let mut miners = Vec::new();
        while miners.len() < MAX_POOL_CONNECTIONS {
            let mut connecting = JoinSet::new();
            for index in miners.len()..(miners.len() + 64).min(MAX_POOL_CONNECTIONS) {
                connecting.spawn(async move {
                    let mut miner = Miner::connect(address).await;
                    miner.handshake(&format!("{}.{index}", hex(&MINER))).await;
                    miner
                });
            }
            miners.extend(connecting.join_all().await);
        }
        println!("{} miners ready in {:?}", miners.len(), started.elapsed());
        assert_eq!(handle.view().miners.len(), MAX_POOL_CONNECTIONS);

        // Shares with a rolled time are refused after the locks every share takes, and unlike
        // valid ones, which are all blocks at test difficulty, they leave the tip alone.
        let mut submitting = JoinSet::new();
        for (index, mut miner) in miners.drain(..).enumerate() {
            submitting.spawn(async move {
                let mut waits = Vec::new();
                tokio::time::sleep(Duration::from_millis(index as u64 % 500)).await;
                for _ in 0..ROUNDS {
                    let job = miner.job.clone().unwrap();
                    let params = json!(["x", job[0], "00000000", "00000001", "00000000"]);
                    let sent = Instant::now();
                    let answer = miner.call("mining.submit", params).await;
                    waits.push(sent.elapsed());
                    assert!(answer["error"].is_array(), "{answer}");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                (miner, waits)
            });
        }
        let (mut miners, waits): (Vec<_>, Vec<_>) = submitting.join_all().await.into_iter().unzip();
        let mut waits = waits.into_iter().flatten().collect::<Vec<_>>();
        waits.sort();
        let slow = waits[waits.len() * 99 / 100];
        println!(
            "{} shares: median {:?}, 99% within {slow:?}, slowest {:?}",
            waits.len(),
            waits[waits.len() / 2],
            waits.last().unwrap()
        );
        assert!(slow < Duration::from_millis(500), "{slow:?}");

        for _ in 0..5 {
            let params = miners[0].solve(0).1;
            let height = node.lock().await.status().height;
            let sent = Instant::now();
            let accepted = miners[0].call("mining.submit", params).await;
            assert_eq!(accepted["result"], json!(true), "{accepted}");
            assert_eq!(node.lock().await.status().height, height + 1);
            let tip = stratum_previous_hash(&node.lock().await.status().tip);
            let mut waiting = JoinSet::new();
            for mut miner in miners.drain(..) {
                let tip = tip.clone();
                waiting.spawn(async move {
                    while miner.job.as_ref().unwrap()[1] != json!(tip) {
                        miner.receive().await;
                    }
                    miner
                });
            }
            miners = waiting.join_all().await;
            let spread = sent.elapsed();
            println!("new tip at every miner in {spread:?}");
            assert!(spread < Duration::from_secs(2), "{spread:?}");
        }
    }

    #[test]
    fn vardiff_aims_at_ten_seconds_and_stays_below_the_network() {
        // 30 shares in 100 s is three times too fast; 30 in 30 s would be ten, capped at four.
        assert!((vardiff(1_000.0, 1e9, 30, 100.0) - 3_000.0).abs() < 1e-6);
        assert_eq!(vardiff(1_000.0, 1e9, 30, 30.0), 4_000.0);
        // A flood at a tiny network difficulty cannot push it up, nor ever to infinity.
        let mut difficulty = DEFAULT_DIFFICULTY;
        for _ in 0..1_000 {
            difficulty = vardiff(difficulty, 0.01, 30, 0.001);
        }
        assert_eq!(difficulty, MIN_DIFFICULTY);
        let mut difficulty = 1.0;
        for _ in 0..1_000 {
            difficulty = vardiff(difficulty, 5_000.0, 30, 0.001);
        }
        assert_eq!(difficulty, 5_000.0);
        // Once the network falls back, so does the difficulty, at once.
        assert_eq!(vardiff(difficulty, 100.0, 1, 10.0), 100.0);
        // One share in 60 s is too slow, but never below the minimum.
        assert_eq!(vardiff(2.0, 1e9, 1, 60.0), MIN_DIFFICULTY);
        assert_eq!(vardiff(1_000.0, 1e9, 6, 60.0), 1_000.0);
    }

    #[tokio::test]
    async fn a_line_split_across_a_cancelled_read_is_kept_whole() {
        let (mut sender, receiver) = tokio::io::duplex(64);
        let mut reader = BufReader::new(receiver);
        let mut line = Vec::new();
        sender.write_all(b"{\"id\":1,").await.unwrap();
        // The read is cancelled, as when a work update wins the `select!`.
        let cancelled =
            tokio::time::timeout(Duration::from_millis(20), read_line(&mut reader, &mut line))
                .await;
        assert!(cancelled.is_err());
        sender
            .write_all(b"\"method\":\"x\"}\r\nnext")
            .await
            .unwrap();
        assert!(read_line(&mut reader, &mut line).await.unwrap());
        assert_eq!(line, b"{\"id\":1,\"method\":\"x\"}");
        line.clear();
        drop(sender);
        // A partial last line at the end of the stream is no message.
        assert!(!read_line(&mut reader, &mut line).await.unwrap());
    }

    #[test]
    fn previous_hashes_are_word_swapped_internal_bytes() {
        let mut parent = [0; 32];
        for (index, byte) in parent.iter_mut().enumerate() {
            *byte = index as u8;
        }
        // Internal order is the reverse, 1f 1e .. 00; each 4-byte word is then reversed again.
        assert_eq!(
            stratum_previous_hash(&parent),
            "1c1d1e1f18191a1b14151617101112130c0d0e0f08090a0b0405060700010203"
        );
    }

    #[test]
    fn difficulty_one_is_bitcoins() {
        let mut target = [0; 32];
        target[4] = 0xff;
        target[5] = 0xff;
        assert!((difficulty_of(&target) - 1.0).abs() < 1e-9);
        // 2^232 is 2^24 / 0xffff times difficulty 1's target.
        let mut target = [0; 32];
        target[2] = 0x01;
        let scaled = difficulty_of(&target) * 256.0 * 65_536.0 / 65_535.0;
        assert!((scaled - 1.0).abs() < 1e-3, "{scaled}");
    }

    #[tokio::test]
    async fn authorizing_again_does_not_let_a_share_count_twice() {
        const DIFFICULTY: f64 = 2e-5;
        let (pool, node, _directory) = pool_in_mode(PoolMode::Fpps, 0, None).await;
        let handle = PoolHandle::new(pool.preference(), None);
        let board = Arc::new(WorkBoard::new(
            handle.clone(),
            node,
            Arc::new(|| Some(POOL_KEY)),
        ));
        // At test difficulty every share is a block, which would move the tip. No hash meets this
        // target, so the share leaves the template in place.
        let key = PoolMode::Fpps.template_key(MINER);
        let prepared = board.prepare().await.unwrap();
        let mut block = board.build(&prepared, key).unwrap().block.clone();
        block.header.target = [0; 32];
        let mut job = Job::new(block, Some((UNITS_PER_IUNA, 0)), Instant::now());
        job.network_difficulty = DIFFICULTY;
        let job = Arc::new(job);
        {
            let mut state = board.state.lock().await;
            state.tip = Some(job.parent());
            state.jobs.insert(key, Arc::clone(&job));
        }
        let remote = SocketAddr::from(([127, 0, 0, 1], 4000));
        let slots = Arc::new(ConnectionSlots::new(ConnectionLimits::default()));
        slots.acquire(remote.ip()).unwrap();
        let mut session = Session::new(handle.clone(), board, None, remote, slots);
        session.subscribed = true;

        let mut block = job.block.clone();
        block.header.extranonce = u64::from(session.extranonce1) << 32;
        while difficulty_of(&block.hash()) < DIFFICULTY {
            block.header.nonce += 1;
        }
        // The second address shows that the share is spent for the whole connection.
        for (round, address) in [MINER, MINER, [0x5b; 32]].iter().enumerate() {
            let replies = session.authorize(&json!(1), &[json!(hex(address))]).await;
            assert_eq!(replies[0]["result"], json!(true));
            let share = [
                json!("worker"),
                json!(format!("{:x}", session.next_job)),
                json!("00000000"),
                json!(format!("{:08x}", job.time)),
                json!(format!("{:08x}", block.header.nonce)),
            ];
            let result = session.submit(&share).await;
            if round == 0 {
                assert!(result.is_ok());
            } else {
                assert!(matches!(result, Err(Rejection::Duplicate)), "round {round}");
            }
            assert_eq!(handle.view().owed, UNITS_PER_IUNA);
        }

        // A new share earns nothing once this place is on hold for the address, and does again
        // for another address.
        for _ in 0..20 {
            handle.ledger().count_work(&MINER, "127.0.0.1", 1.0, false);
        }
        for (address, owed) in [(MINER, 1), ([0x5b; 32], 2)] {
            block.header.nonce += 1;
            while difficulty_of(&block.hash()) < DIFFICULTY {
                block.header.nonce += 1;
            }
            session.authorize(&json!(1), &[json!(hex(&address))]).await;
            let share = [
                json!("worker"),
                json!(format!("{:x}", session.next_job)),
                json!("00000000"),
                json!(format!("{:08x}", job.time)),
                json!(format!("{:08x}", block.header.nonce)),
            ];
            let result = session.submit(&share).await;
            assert_eq!(matches!(result, Err(Rejection::Held)), address == MINER);
            assert_eq!(handle.view().owed, owed * UNITS_PER_IUNA);
        }
    }

    #[tokio::test]
    async fn an_inflated_payout_does_not_raise_the_fpps_share_price() {
        let (_handle, node, _directory) = pool_in_mode(PoolMode::Fpps, 0, None).await;
        let node = node.lock().await;
        let parent = node.chain().tip();
        let cap = INITIAL_LEDGER_SUBSIDY / 10;
        assert_eq!(share_price(parent, 40_000), 40_000);
        assert_eq!(share_price(parent, cap), cap);
        assert_eq!(share_price(parent, 1_000 * cap), cap);
    }

    #[tokio::test]
    async fn an_fpps_miner_cannot_change_the_price_of_work_it_has() {
        let (pool, node, _directory) = pool_in_mode(PoolMode::Fpps, 0, None).await;
        let handle = PoolHandle::new(pool.preference(), None);
        let board = Arc::new(WorkBoard::new(
            handle.clone(),
            node,
            Arc::new(|| Some(POOL_KEY)),
        ));
        let key = PoolMode::Fpps.template_key(MINER);
        let prepared = board.prepare().await.unwrap();
        let block = board.build(&prepared, key).unwrap().block.clone();
        let template = |prepared_at| {
            let mut job = Job::new(block.clone(), Some((UNITS_PER_IUNA, 0)), prepared_at);
            job.network_difficulty = 1e9;
            Arc::new(job)
        };
        let first = template(Instant::now());
        {
            let mut state = board.state.lock().await;
            state.tip = Some(first.parent());
            state.jobs.insert(key, first);
        }
        let remote = SocketAddr::from(([127, 0, 0, 1], 4000));
        let slots = Arc::new(ConnectionSlots::new(ConnectionLimits::default()));
        slots.acquire(remote.ip()).unwrap();
        let mut session = Session::new(handle, Arc::clone(&board), None, remote, slots);
        let suggest = json!({ "id": 1, "method": "mining.suggest_difficulty", "params": [5e6] });
        let sent = |session: &Session| session.jobs.back().unwrap().1.difficulty;

        // Not by suggesting one, before or after it has the work, nor by authorizing again.
        session.subscribed = true;
        session.handle_message(suggest.clone()).await;
        session.authorize(&json!(1), &[json!(hex(&MINER))]).await;
        assert_eq!(sent(&session), DEFAULT_DIFFICULTY);
        let replies = session.handle_message(suggest).await;
        assert_eq!(replies, [reply(&json!(1), json!(true))]);
        session.authorize(&json!(1), &[json!(hex(&MINER))]).await;
        assert_eq!(sent(&session), DEFAULT_DIFFICULTY);

        // Not by its share rate either: vardiff waits for a template prepared later.
        session.window_shares = 29;
        assert!(!session.retarget());
        session.window_shares = 29;
        assert!(!session.retarget());
        session.new_work(false).await;
        assert_eq!(sent(&session), DEFAULT_DIFFICULTY);
        let later = template(Instant::now());
        board.state.lock().await.jobs.insert(key, later);
        session.new_work(false).await;
        // Two full windows at one difficulty raise it once.
        assert_eq!(sent(&session), DEFAULT_DIFFICULTY * 4.0);
        assert!(session.aimed.is_none());
    }

    /// The node after a crash: the same chain and an empty mempool.
    fn reopened(directory: &tempfile::TempDir) -> (SharedConsensusNode, tempfile::TempDir) {
        let copy = tempfile::tempdir().unwrap();
        for entry in std::fs::read_dir(directory.path()).unwrap() {
            let entry = entry.unwrap();
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with("chain.sqlite3")
            {
                std::fs::copy(entry.path(), copy.path().join(entry.file_name())).unwrap();
            }
        }
        let store = ConsensusChainStore::open(copy.path().join("chain.sqlite3")).unwrap();
        (Arc::new(Mutex::new(Node::open(store).unwrap())), copy)
    }

    #[tokio::test]
    async fn a_payout_the_mempool_lost_is_sent_again_and_not_paid_twice() {
        let (pool, node, directory) = pool_on_stratum_heights(0).await;
        // Its own handle, as the running pool settles payouts too.
        let ledger = tempfile::tempdir().unwrap();
        let path = ledger.path().join("pool.json");
        let handle = PoolHandle::new(pool.preference(), Some(path.clone()));
        handle.credit(&MINER, u128::from(UNITS_PER_IUNA / 2) * CREDIT_PER_UNIT);
        handle
            .set_preference(PoolPreference {
                payout_threshold: UNITS_PER_IUNA / 10,
                ..handle.preference()
            })
            .unwrap();
        let wallet = Arc::new(Wallet::from_seed(GENESIS_SEED));
        let unlocked: PayoutWallet = {
            let wallet = Arc::clone(&wallet);
            Arc::new(move || Some(Arc::clone(&wallet)))
        };
        pay_due(&handle, &node, &unlocked, None).await;
        let id: Hash = decode_hex(&handle.view().payouts[0].transaction)
            .unwrap()
            .try_into()
            .unwrap();

        // The ledger on disk is enough to send the very same transaction again.
        let handle = PoolHandle::new(handle.preference(), Some(path));
        let (node, _copy) = reopened(&directory);
        assert!(!node.lock().await.has_pending_transaction(&id));
        pay_due(&handle, &node, &unlocked, None).await;
        assert!(node.lock().await.has_pending_transaction(&id));
        let view = handle.view();
        assert_eq!((view.owed, view.payouts.len()), (0, 1));
        assert_eq!(view.payouts[0].status, PayoutStatus::Pending);

        // As after a reorg that mines the other spend below the height the payout was sent at.
        for payout in &mut handle.ledger().payouts {
            payout.sent_at_height += 100;
        }

        // Another spend of its input wins. Only once that is deep is the miner owed again.
        let (node, _copy) = reopened(&directory);
        wallet
            .submit_ticket(
                &mut *node.lock().await,
                TicketParameters {
                    budget: minimum_ticket_budget(1, INITIAL_LEDGER_SUBSIDY).unwrap(),
                    duration: 1,
                    fee: 1_000,
                    mining_public_key: [9; 32],
                    lottery_seed: [1; 32],
                },
            )
            .unwrap();
        let locked: PayoutWallet = Arc::new(|| None);
        for confirmations in 0..=PAYOUT_CONFIRMATIONS {
            if confirmations > 0 {
                let mut node = node.lock().await;
                let prepared = node.prepare_next().unwrap();
                let timestamp = prepared.timestamp(unix_time_secs()).unwrap();
                let block = prepared.mine(timestamp, [3; 32]).unwrap();
                assert!(node.submit_block(block, timestamp).unwrap());
            }
            pay_due(&handle, &node, &locked, None).await;
            let settled = confirmations == PAYOUT_CONFIRMATIONS;
            let view = handle.view();
            assert_eq!(view.owed, if settled { UNITS_PER_IUNA / 2 } else { 0 });
            assert_eq!(
                view.payouts[0].status == PayoutStatus::Dropped,
                settled,
                "{confirmations}"
            );
        }
        assert!(handle.ledger().transactions.is_empty());
    }

    #[tokio::test]
    async fn the_daily_limit_and_a_hold_stop_payouts_and_say_so() {
        let (pool, node, _directory) = pool_on_stratum_heights(0).await;
        let handle = PoolHandle::new(pool.preference(), None);
        let limit = UNITS_PER_IUNA / 4;
        handle
            .set_preference(PoolPreference {
                payout_threshold: UNITS_PER_IUNA / 10,
                daily_loss_limit: Some(limit),
                ..handle.preference()
            })
            .unwrap();
        let wallet = Arc::new(Wallet::from_seed(GENESIS_SEED));
        let unlocked: PayoutWallet = Arc::new(move || Some(Arc::clone(&wallet)));
        handle.credit(&MINER, u128::from(UNITS_PER_IUNA) * CREDIT_PER_UNIT);

        // A miner on hold gets nothing until the operator releases it.
        for _ in 0..15 {
            handle
                .ledger()
                .count_work(&MINER, "203.0.113.9", 1.0, false);
        }
        pay_due(&handle, &node, &unlocked, None).await;
        let view = handle.view();
        assert!(view.payouts.is_empty() && view.accounts[0].held);
        assert_eq!(view.accounts[0].held_sources, ["203.0.113.9"]);
        assert!(view.payout_error.unwrap().starts_with("1 miner is on hold"));
        assert!(handle.release(Some("xyz")).is_err());
        assert!(handle.release(Some(&"ab".repeat(32))).is_err());
        handle.release(Some(&hex(&MINER))).unwrap();

        // Then only what the limit leaves, once.
        for _ in 0..2 {
            pay_due(&handle, &node, &unlocked, None).await;
            let view = handle.view();
            assert_eq!(view.payouts.len(), 1);
            assert_eq!((view.payouts[0].amount, view.paid_last_day), (limit, limit));
            assert_eq!(
                view.payout_error.as_deref(),
                Some("1 miner waits for a payout: the daily loss limit is reached")
            );
        }
    }
}
