//! The node's mining pool: a Stratum v1 server, so mining hardware such as a Bitaxe can mine
//! Heartbeats. Work comes from the node's own block templates. Each block pays through its
//! header's reward split as the pool mode decides, and the node's fee is what the split leaves for
//! the node's own key. Nothing here is consensus: a share is only this pool's bookkeeping, and a
//! block a miner finds is checked by the node like any other.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc, Mutex as StdMutex, RwLock,
        atomic::{AtomicU32, AtomicU64, Ordering},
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
    },
    app::consensus_node::PreparedHeartbeat,
    app::pool_policy::{PoolMode, parse_worker},
    consensus::{Address, Hash, HeartbeatBlock, PublicKey, chain_params},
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
/// Where a miner starts unless it suggests a difficulty itself.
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
pub const MAX_POOL_CONNECTIONS: usize = 64;
/// Miners behind one NAT share an address, so this stays generous.
const MAX_CONNECTIONS_PER_IP: usize = 32;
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
const MAX_USER_AGENT_CHARS: usize = 64;

/// The node key that receives what a reward split leaves: the node wallet's, which exists even
/// while the wallet is locked.
pub type PayoutKey = Arc<dyn Fn() -> Option<PublicKey> + Send + Sync>;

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
    miners: StdMutex<BTreeMap<u64, MinerStats>>,
    blocks: StdMutex<VecDeque<FoundBlockView>>,
    /// The network difficulty of the current work, for the operator.
    network_difficulty: StdMutex<Option<f64>>,
}

#[derive(Clone, Debug, Default)]
struct ServerStatus {
    listening: Option<SocketAddr>,
    error: Option<String>,
    work_error: Option<String>,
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
    pub listening: Option<String>,
    pub error: Option<String>,
    pub work_error: Option<String>,
    pub activation_height: u64,
    pub network_difficulty: Option<f64>,
    pub hashrate: f64,
    pub miners: Vec<MinerView>,
    pub blocks: Vec<FoundBlockView>,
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
        Self {
            shared: Arc::new(PoolShared {
                preference: RwLock::new(preference),
                preference_path,
                changes: watch::channel(0).0,
                status: StdMutex::default(),
                miners: StdMutex::default(),
                blocks: StdMutex::default(),
                network_difficulty: StdMutex::default(),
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

    /// Saves and applies new settings. A new port or switch rebinds the listener and drops its
    /// miners, which reconnect; a new fee applies from the next template.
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
        }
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
    relay: Option<ConsensusRelay>,
) {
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
                if changes.changed().await.is_err() {
                    return;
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
        let connections = Arc::new(ConnectionSlots::default());
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, remote)) = accepted else {
                        // Out of file descriptors, say; retrying at once would only spin.
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    };
                    if !connections.acquire(remote.ip()) {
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
                    if next.enabled != preference.enabled || next.port != preference.port {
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

/// One block template for the miners of one payout key.
struct Job {
    block: HeartbeatBlock,
    coinbase_prefix: String,
    coinbase_suffix: String,
    previous_hash: String,
    bits: u32,
    time: u32,
    network_difficulty: f64,
}

impl Job {
    fn new(block: HeartbeatBlock) -> Self {
        let (prefix, suffix) = block.header.coinbase_parts();
        Self {
            coinbase_prefix: hex(&prefix),
            coinbase_suffix: hex(&suffix),
            previous_hash: stratum_previous_hash(&block.header.parent.unwrap_or_default()),
            bits: crate::consensus::compact_target(&block.header.target),
            time: block.header.timestamp as u32,
            network_difficulty: difficulty_of(&block.header.target),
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

    /// The node's next block, if Stratum may mine it.
    async fn prepare(&self) -> Result<PreparedWork> {
        let miner_public_key = (self.payout_key)()
            .context("create the node wallet first: the pool's share is paid to it")?;
        let work = self
            .node
            .lock()
            .await
            .prepare_next()
            .context("preparing pool work")?;
        let height = work.parent().height + 1;
        if height < chain_params().stratum_pow_height {
            anyhow::bail!(
                "Stratum mining starts at Heartbeat {}; the next is {height}",
                chain_params().stratum_pow_height
            );
        }
        let timestamp = work.timestamp(unix_time_secs())?;
        Ok(PreparedWork {
            work,
            timestamp,
            miner_public_key,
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
            Ok(block) => {
                let job = Job::new(block);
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

/// A job as one connection was sent it, under its own ID and at the difficulty then in force.
struct SentJob {
    job: Arc<Job>,
    difficulty: f64,
}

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
    /// The network difficulty of the last job sent; vardiff never aims above it.
    network_difficulty: f64,
    /// The difficulty the miner was last told, so it is resent only when it changes.
    announced: Option<f64>,
    jobs: VecDeque<(String, SentJob)>,
    next_job: u64,
    seen: HashSet<(u64, u32, u32, u32)>,
    window_started: Instant,
    window_shares: u32,
    rejections_in_a_row: u32,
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
            network_difficulty: f64::INFINITY,
            announced: None,
            jobs: VecDeque::new(),
            next_job: 0,
            seen: HashSet::new(),
            window_started: Instant::now(),
            window_shares: 0,
            rejections_in_a_row: 0,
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
        let key = self.handle.preference().mode.template_key(address);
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
            self.seen.clear();
        }
        // A share above the network difficulty would hide blocks the miner found. Below
        // [`MIN_DIFFICULTY`] that is the network's: firmware that refuses it keeps its previous
        // difficulty, and every share it then sends is a block anyway.
        self.network_difficulty = job.network_difficulty;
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
        // when it meets the lower of the job's and the current one.
        let required = self
            .announced
            .map_or(sent.difficulty, |announced| sent.difficulty.min(announced));
        if self.board.current_tip().await != Some(job.parent()) {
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
        // allows. Jobs of one template differ only in difficulty, so the job ID is not part of it.
        if !self.seen.insert((extranonce, nonce, version, job.time)) {
            self.count(|miner| miner.rejected += 1);
            return Err(Rejection::Duplicate);
        }
        let now = Instant::now();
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
        if hash <= block.header.target {
            self.submit_block(block, &worker, address).await;
        }
        Ok(self.retarget())
    }

    async fn submit_block(&self, block: HeartbeatBlock, worker: &str, address: Address) {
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
        let next = vardiff(
            self.difficulty,
            self.network_difficulty,
            self.window_shares,
            elapsed,
        );
        self.window_started = Instant::now();
        self.window_shares = 0;
        let changed = next != self.difficulty;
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
#[derive(Default)]
struct ConnectionSlots {
    per_ip: StdMutex<HashMap<IpAddr, usize>>,
}

impl ConnectionSlots {
    fn acquire(&self, ip: IpAddr) -> bool {
        let mut per_ip = self.per_ip.lock().expect("pool connections lock poisoned");
        let total: usize = per_ip.values().sum();
        let count = per_ip.entry(ip).or_default();
        if total >= MAX_POOL_CONNECTIONS || *count >= MAX_CONNECTIONS_PER_IP {
            if *count == 0 {
                per_ip.remove(&ip);
            }
            return false;
        }
        *count += 1;
        true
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

#[derive(Debug)]
enum Rejection {
    Malformed,
    Unauthorized,
    Stale,
    Duplicate,
    LowDifficulty,
    VersionBits,
    Time,
}

impl Rejection {
    /// The codes pools commonly use, which firmware shows.
    fn code(&self) -> i64 {
        match self {
            Self::Stale => 21,
            Self::Duplicate => 22,
            Self::LowDifficulty => 23,
            Self::Unauthorized => 24,
            Self::Malformed | Self::VersionBits | Self::Time => 20,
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
        app::consensus_node::Node,
        consensus::{RewardShare, address_from_public_key},
    };

    const POOL_KEY: PublicKey = [14; 32];
    const MINER: Address = [0x5a; 32];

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
        let handle = PoolHandle::new(
            PoolPreference {
                enabled: true,
                port,
                mode: PoolMode::Solo,
                fee_basis_points,
            },
            None,
        );
        tokio::spawn(run_pool(
            handle.clone(),
            Arc::clone(&node),
            Arc::new(|| Some(POOL_KEY)),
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
}
