use std::{
    env,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use getrandom::getrandom;
use iuna::{
    adapters::{
        consensus_http::{
            ConsensusHttpState, WalletState, operator_router, operator_token_hash,
            public_wallet_router, submit_bootstrap_ticket,
        },
        consensus_local_state::{self, MempoolSnapshot, P2pPreference},
        consensus_network::{
            ConsensusNetwork, ConsensusRelay, P2pAdvertisement, PeerAddress, SharedConsensusNode,
            seed_added_peers,
        },
        consensus_store::ConsensusChainStore,
        consensus_ui_store::ConsensusUiStore,
        consensus_wallet_store,
        http_listener::{
            AdmittedListener, MAX_OPERATOR_HTTP_CONNECTIONS, MAX_PUBLIC_HTTP_CONNECTIONS,
            raise_open_file_limit,
        },
        pool_stats::run_pool_stats,
        stratum_pool::{PayoutKey, PayoutWallet, PoolHandle, run_pool},
    },
    app::{
        consensus_node::Node,
        mining_policy::{automatic_ticket_budget, recommended_ticket_budget},
        wallet_commands::TicketParameters,
    },
    consensus::{LEDGER_TARGET_INTERVAL_HEARTBEATS, Network, chain_params, select_network},
};
use tokio::{
    net::TcpListener,
    sync::{Mutex, watch},
};

mod legacy_data;

#[derive(Debug, Eq, PartialEq)]
struct Options {
    network: Network,
    data_dir: PathBuf,
    http_addr: SocketAddr,
    /// Host names a non-loopback `--http` listener answers besides IP addresses and localhost.
    http_hosts: Vec<String>,
    wallet_endpoint_addr: Option<SocketAddr>,
    p2p_addr: SocketAddr,
    p2p_addr_configured: bool,
    peers: Vec<PeerAddress>,
    bootstrap_peers: Vec<PeerAddress>,
    no_bootstrap_peers: bool,
}

/// Public nodes a fresh node starts from, so it finds the network before anyone types an address.
const KNOWN_NODES: &str = include_str!("../KNOWN_NODES.txt");
const KNOWN_TESTNET_NODES: &str = include_str!("../KNOWN_TESTNET_NODES.txt");

fn known_nodes(text: &str) -> Result<Vec<PeerAddress>> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| line.parse().context("parsing KNOWN_NODES.txt"))
        .collect()
}

impl Default for Options {
    fn default() -> Self {
        Self {
            network: Network::Mainnet,
            data_dir: default_data_dir(),
            http_addr: "127.0.0.1:8080"
                .parse()
                .expect("valid default HTTP address"),
            http_hosts: Vec::new(),
            wallet_endpoint_addr: None,
            p2p_addr: "0.0.0.0:9444".parse().expect("valid default P2P address"),
            p2p_addr_configured: false,
            peers: Vec::new(),
            bootstrap_peers: Vec::new(),
            no_bootstrap_peers: false,
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let Some(options) = parse_options(env::args().skip(1))? else {
        print_help();
        return Ok(());
    };
    select_network(options.network).map_err(anyhow::Error::msg)?;
    raise_open_file_limit();
    std::fs::create_dir_all(&options.data_dir)
        .with_context(|| format!("creating data directory {}", options.data_dir.display()))?;
    let _data_dir_lock = lock_data_dir(&options.data_dir)?;
    for (source, backup) in legacy_data::archive(&options.data_dir)? {
        eprintln!(
            "legacy data: moved {} to {}",
            source.display(),
            backup.display()
        );
    }
    let p2p_preference =
        consensus_local_state::load_p2p(&options.data_dir).unwrap_or_else(|error| {
            eprintln!("saved P2P preference ignored: {error:#}");
            P2pPreference::default()
        });
    let p2p_addr = if options.p2p_addr_configured {
        options.p2p_addr
    } else {
        SocketAddr::new(
            if p2p_preference.public_enabled {
                [0, 0, 0, 0].into()
            } else {
                [127, 0, 0, 1].into()
            },
            p2p_preference.bind_port,
        )
    };
    let p2p_active_public = !p2p_addr.ip().is_loopback();
    let initial_advertisement = if p2p_active_public {
        p2p_preference
            .public_address
            .clone()
            .unwrap_or_else(|| format!("0.0.0.0:{}", p2p_addr.port()))
            .parse::<PeerAddress>()
            .ok()
    } else {
        None
    };
    let p2p_advertisement = P2pAdvertisement::new(initial_advertisement);
    let chain_store = ConsensusChainStore::open(options.data_dir.join("chain.sqlite3"))?;
    let wallet_path = options.data_dir.join("wallet.json");
    let node_instance_id = consensus_local_state::load_or_create_instance_id(&options.data_dir)?;
    let wallet_password = env::var("IUNA_WALLET_PASSWORD").ok();
    if wallet_password.as_deref() == Some("") {
        bail!("IUNA_WALLET_PASSWORD must not be empty");
    }
    let wallet = match (wallet_path.exists(), wallet_password.as_deref()) {
        (true, Some(password)) => match consensus_wallet_store::load(&wallet_path, password) {
            Ok(wallet) => Some(Arc::new(wallet)),
            Err(error) => {
                eprintln!("wallet remains locked: {error}");
                None
            }
        },
        // Initial Setup must show and verify the recovery phrase for new wallets.
        (false, Some(_)) => None,
        (_, None) => None,
    };
    let wallet_public_key = match &wallet {
        Some(wallet) => Some(wallet.public_key()),
        None if wallet_path.exists() => Some(consensus_wallet_store::public_key(&wallet_path)?),
        None => None,
    };
    let operator_token_hash = env::var("IUNA_OPERATOR_TOKEN")
        .ok()
        .map(|token| operator_token_hash(&token))
        .transpose()?;
    if operator_token_hash.is_some() && !options.http_addr.ip().is_loopback() {
        bail!("management API requires a loopback --http address");
    }
    let insecure_operator_api = env::var("IUNA_INSECURE_OPERATOR_API").as_deref() == Ok("1");
    let trusted_management = options.http_addr.ip().is_loopback() || insecure_operator_api;
    if insecure_operator_api {
        eprintln!("warning: unauthenticated operator API enabled for local development");
    }
    if let Some(wallet_addr) = options.wallet_endpoint_addr {
        if wallet_addr.port() == options.http_addr.port() {
            bail!("wallet endpoint port must differ from the operator HTTP port");
        }
        if wallet_addr.port() == p2p_addr.port() {
            bail!("wallet endpoint port must differ from the P2P listener port");
        }
    }
    let node = Arc::new(Mutex::new(Node::open(chain_store)?));
    let (ui_store, projected_tip) = {
        let node = node.lock().await;
        let ui_store = open_ui_store(&options.data_dir.join("ui.sqlite3"), node.chain())?;
        (ui_store, node.status().tip)
    };
    let mempool_path = consensus_local_state::mempool_path(&options.data_dir);
    match consensus_local_state::load_mempool(&mempool_path) {
        Ok(saved)
            if !saved.transactions.is_empty()
                || !saved.tickets.is_empty()
                || !saved.candidates.is_empty() =>
        {
            let total = saved.transactions.len() + saved.tickets.len() + saved.candidates.len();
            let restored = node.lock().await.restore_mempool(
                saved.transactions,
                saved.tickets,
                saved.candidates,
            );
            println!("mempool: restored {restored} of {total} saved entries");
        }
        Ok(_) => {}
        Err(error) => eprintln!("saved mempool ignored: {error:#}"),
    }

    let peer_store = options.data_dir.join("peers.json");
    seed_added_peers(&peer_store, &options.bootstrap_peers)?;
    let network = ConsensusNetwork::start_configured(
        Arc::clone(&node),
        p2p_addr,
        options.peers,
        Some(peer_store),
        p2p_advertisement.clone(),
    )
    .await?;
    let http_listener = TcpListener::bind(options.http_addr)
        .await
        .with_context(|| format!("binding operator HTTP listener on {}", options.http_addr))?;
    let http_addr = http_listener.local_addr()?;
    let wallet_listener = match options.wallet_endpoint_addr {
        Some(addr) => Some(
            TcpListener::bind(addr)
                .await
                .with_context(|| format!("binding public wallet listener on {addr}"))?,
        ),
        None => None,
    };
    println!("IUNA node · {}", chain_params().name);
    println!("operator API: http://{http_addr}/api/status");
    if operator_token_hash.is_some() {
        println!("management UI: http://{http_addr}/ (operator token)");
    } else if trusted_management {
        println!("management UI: http://{http_addr}/ (local browser, no token)");
    } else {
        println!("management UI: disabled");
    }
    println!("P2P listener: {}", network.local_addr());
    if let Some(listener) = &wallet_listener {
        println!("public wallet endpoint: http://{}", listener.local_addr()?);
    } else {
        println!("public wallet endpoint: disabled");
    }

    let projection_node = Arc::clone(&node);
    let projection_store = ui_store.clone();
    let projection = tokio::spawn(async move {
        let mut projected_tip = projected_tip;
        loop {
            let prepared = {
                let node = projection_node.lock().await;
                let tip = node.status().tip;
                (tip != projected_tip)
                    .then(|| (tip, projection_store.prepare_projection(node.chain())))
            };
            if let Some((tip, batch)) = prepared {
                // Only the build needs the node; the commit waits for the disk.
                let store = projection_store.clone();
                let result = tokio::task::spawn_blocking(move || store.apply_projection(&batch?))
                    .await
                    .context("joining screen-data projection")
                    .and_then(|result| result);
                if let Err(error) = result {
                    eprintln!("screen-data projection failed: {error:#}");
                } else {
                    projected_tip = tip;
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    });

    let relay = network.relay();
    let peers = network.peer_registry();
    let wallet_state = Arc::new(RwLock::new(WalletState {
        path: wallet_path,
        unlocked: wallet,
        public_key: wallet_public_key,
    }));
    // Resume mining after a restart when the operator left it on and the wallet is unlocked.
    let preference = consensus_local_state::load_mining(&consensus_local_state::mining_path(
        &wallet_state
            .read()
            .expect("wallet state lock poisoned")
            .path,
    ))
    .unwrap_or_else(|error| {
        eprintln!("saved mining preference ignored: {error:#}");
        None
    });
    let wallet_unlocked = wallet_state
        .read()
        .expect("wallet state lock poisoned")
        .unlocked
        .is_some();
    let heartbeat_mining = Arc::new(AtomicBool::new(
        preference.is_some_and(|preference| preference.enabled) && wallet_unlocked,
    ));
    let heartbeat_mining_workers = Arc::new(AtomicUsize::new(
        preference.map_or(1, |preference| preference.workers.clamp(1, 256)),
    ));
    let heartbeat_hashes = Arc::new(AtomicU64::new(0));
    let ledger_mining = Arc::new(AtomicBool::new(
        preference.is_some_and(|preference| preference.ledger_enabled) && wallet_unlocked,
    ));
    let ledger_last_ticket_height = Arc::new(AtomicU64::new(
        preference
            .and_then(|preference| preference.last_ledger_ticket_height)
            .and_then(|height| height.checked_add(1))
            .unwrap_or(0),
    ));
    let (stop_persistence, persistence_stopped) = watch::channel(false);
    let persistence = tokio::spawn(persist_mempool(
        Arc::clone(&node),
        mempool_path.clone(),
        persistence_stopped,
    ));
    let mining = tokio::spawn(run_heartbeat_miner(
        Arc::clone(&node),
        Arc::clone(&wallet_state),
        Arc::clone(&heartbeat_mining),
        Arc::clone(&heartbeat_mining_workers),
        Arc::clone(&heartbeat_hashes),
        relay.clone(),
    ));
    let ledger_mining_task = tokio::spawn(run_ledger_miner(
        Arc::clone(&node),
        Arc::clone(&wallet_state),
        Arc::clone(&heartbeat_mining),
        Arc::clone(&heartbeat_mining_workers),
        Arc::clone(&ledger_mining),
        Arc::clone(&ledger_last_ticket_height),
        relay.clone(),
    ));
    let pool_preference =
        consensus_local_state::load_pool(&options.data_dir).unwrap_or_else(|error| {
            eprintln!("saved pool preference ignored: {error:#}");
            consensus_local_state::PoolPreference::default()
        });
    let pool = PoolHandle::new(
        pool_preference,
        Some(consensus_local_state::pool_path(&options.data_dir)),
    );
    let pool_wallet = Arc::clone(&wallet_state);
    let payout_key: PayoutKey = Arc::new(move || {
        pool_wallet
            .read()
            .expect("wallet state lock poisoned")
            .public_key
    });
    let pool_wallet = Arc::clone(&wallet_state);
    let payout_wallet: PayoutWallet = Arc::new(move || {
        pool_wallet
            .read()
            .expect("wallet state lock poisoned")
            .unlocked
            .clone()
    });
    let pool_ledger = pool.clone();
    let pool_task = tokio::spawn(run_pool(
        pool.clone(),
        Arc::clone(&node),
        payout_key,
        payout_wallet,
        Some(relay.clone()),
    ));
    let pool_stats_task = tokio::spawn(run_pool_stats(pool.clone()));
    let http_state = ConsensusHttpState {
        node_instance_id,
        node: Arc::clone(&node),
        ui_store,
        wallet: wallet_state,
        operator_token_hash,
        trusted_management,
        relay: Some(relay),
        peers,
        heartbeat_mining,
        heartbeat_mining_workers,
        heartbeat_hashes,
        ledger_mining,
        ledger_last_ticket_height,
        p2p_preference: Arc::new(RwLock::new(p2p_preference)),
        p2p_preference_path: consensus_local_state::p2p_path(&options.data_dir),
        p2p_runtime_addr: network.local_addr(),
        p2p_command_line_override: options.p2p_addr_configured,
        p2p_advertisement,
        pool,
    };
    let application = operator_router(http_state.clone(), options.http_addr, &options.http_hosts);
    let server = axum::serve(
        AdmittedListener::new(http_listener, MAX_OPERATOR_HTTP_CONNECTIONS),
        application,
    )
    .with_graceful_shutdown(shutdown_signal());
    let wallet_server = async move {
        match wallet_listener {
            Some(listener) => axum::serve(
                AdmittedListener::new(listener, MAX_PUBLIC_HTTP_CONNECTIONS),
                public_wallet_router(http_state),
            )
            .await
            .context("serving public wallet API"),
            None => std::future::pending::<Result<()>>().await,
        }
    };
    let result = tokio::select! {
        result = server => result.context("serving operator API"),
        result = wallet_server => result,
    };
    projection.abort();
    let _ = projection.await;
    mining.abort();
    let _ = mining.await;
    ledger_mining_task.abort();
    let _ = ledger_mining_task.await;
    pool_task.abort();
    let _ = pool_task.await;
    pool_stats_task.abort();
    let _ = pool_stats_task.await;
    // Credit earned since the last periodic save would otherwise be lost.
    pool_ledger.save();
    // Peers stop first, so nothing they relay changes the mempool after its final save. Not
    // aborted: a save already running finishes first, so it cannot land after the final one.
    network.shutdown().await;
    let _ = stop_persistence.send(true);
    let _ = persistence.await;
    result
}

/// Opens and projects the UI database. It only holds a projection of the chain, so a damaged
/// file is deleted and built again instead of keeping the node from starting.
fn open_ui_store(
    path: &std::path::Path,
    chain: &iuna::consensus::Chain,
) -> Result<ConsensusUiStore> {
    let open = || {
        let store = ConsensusUiStore::open(path)?;
        store.project(chain)?;
        anyhow::Ok(store)
    };
    match open() {
        Err(error) if is_corrupt_database(&error) => {
            eprintln!("UI database is damaged and is rebuilt: {error:#}");
            for suffix in ["", "-wal", "-shm"] {
                let mut file = path.as_os_str().to_owned();
                file.push(suffix);
                match std::fs::remove_file(&file) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("removing {}", std::path::Path::new(&file).display())
                        });
                    }
                }
            }
            open()
        }
        result => result,
    }
}

fn is_corrupt_database(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code)
            .is_some_and(|code| {
                matches!(
                    code,
                    rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
                )
            })
    })
}

/// Ctrl-C, or SIGTERM as sent by Docker, systemd and process managers. Either way the node stops
/// its tasks and saves the mempool before it exits.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
                return;
            }
            Err(error) => eprintln!("listening for SIGTERM failed: {error}"),
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// One node per data directory. A second one, such as a node left running by a desktop app that
/// crashed, would write the same chain, mempool and settings files. The operating system releases
/// the lock when the process exits, however it exits.
fn lock_data_dir(data_dir: &std::path::Path) -> Result<std::fs::File> {
    let path = data_dir.join("node.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => bail!(
            "another IUNA node is already using the data directory {}",
            data_dir.display()
        ),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("locking {}", path.display()))
        }
    }
}

/// Writes the mempool to disk whenever it changed, at most every few seconds, so pending
/// transactions and tickets survive a restart.
/// Saves the mempool every 5 seconds when it changed and once more when `stop` is set. Saves run
/// one at a time in this task, so the final one is always the last written.
async fn persist_mempool(
    node: SharedConsensusNode,
    path: PathBuf,
    mut stop: watch::Receiver<bool>,
) {
    let mut saved_generation = None;
    loop {
        tokio::select! {
            () = tokio::time::sleep(Duration::from_secs(5)) => {}
            _ = stop.changed() => {
                if let Err(error) = save_mempool(&node, &path).await {
                    eprintln!("saving mempool on shutdown failed: {error:#}");
                }
                return;
            }
        }
        let generation = node.lock().await.mempool_generation();
        if saved_generation == Some(generation) {
            continue;
        }
        match save_mempool(&node, &path).await {
            Ok(()) => saved_generation = Some(generation),
            Err(error) => eprintln!("saving mempool failed: {error:#}"),
        }
    }
}

async fn save_mempool(node: &SharedConsensusNode, path: &std::path::Path) -> Result<()> {
    let snapshot = {
        let node = node.lock().await;
        MempoolSnapshot {
            transactions: node.pending_transactions(),
            tickets: node.pending_tickets(),
            candidates: node.pending_candidates(),
        }
    };
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || consensus_local_state::save_mempool(&path, &snapshot))
        .await
        .context("mempool save task failed")?
}

/// Rebuild the work template this often so its timestamp and Ledger contents stay current.
const MINING_TEMPLATE_REFRESH: Duration = Duration::from_secs(10);

/// Stops the blocking nonce search when the miner task is aborted, e.g. on shutdown.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

async fn run_heartbeat_miner(
    node: SharedConsensusNode,
    wallet: Arc<RwLock<WalletState>>,
    enabled: Arc<AtomicBool>,
    workers: Arc<AtomicUsize>,
    hashes: Arc<AtomicU64>,
    relay: ConsensusRelay,
) {
    loop {
        if !enabled.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        }
        let Some(wallet) = wallet
            .read()
            .expect("wallet state lock poisoned")
            .unlocked
            .clone()
        else {
            enabled.store(false, Ordering::Relaxed);
            continue;
        };
        // Heartbeat pacing comes only from proof of work and the ASERT target; the miner never
        // waits for the 60-second interval itself.
        let (parent_tip, prepared, timestamp) = {
            let mut node = node.lock().await;
            // Mining resumed from a saved preference never passes the HTTP toggle, so a fresh
            // chain would otherwise wait forever for its first Ledger ticket.
            match submit_bootstrap_ticket(&mut node, wallet.public_key()) {
                Ok(Some(ticket)) => relay.tickets(vec![ticket]),
                Ok(None) => {}
                Err(error) => eprintln!("submitting the bootstrap Ledger ticket failed: {error:#}"),
            }
            let prepared = node
                .prepare_next()
                .and_then(|prepared| Ok((prepared.timestamp(unix_time_secs())?, prepared)));
            match prepared {
                Ok((timestamp, prepared)) => (node.status().tip, prepared, timestamp),
                Err(error) => {
                    eprintln!("preparing Heartbeat mining work failed: {error:#}");
                    drop(node);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            }
        };
        let public_key = wallet.public_key();
        let worker_count = workers.load(Ordering::Relaxed);
        let stop = Arc::new(AtomicBool::new(false));
        let search_stop = Arc::clone(&stop);
        let search_hashes = Arc::clone(&hashes);
        let _stop_on_drop = StopOnDrop(Arc::clone(&stop));
        let mut search = tokio::task::spawn_blocking(move || {
            prepared.mine_until_counted(
                timestamp,
                public_key,
                worker_count,
                &search_stop,
                &search_hashes,
            )
        });
        let refresh_at = tokio::time::Instant::now() + MINING_TEMPLATE_REFRESH;
        let mined = loop {
            tokio::select! {
                result = &mut search => break result,
                _ = tokio::time::sleep(Duration::from_millis(250)) => {
                    let stale = !enabled.load(Ordering::Relaxed)
                        || tokio::time::Instant::now() >= refresh_at
                        || node.lock().await.status().tip != parent_tip;
                    if stale {
                        stop.store(true, Ordering::Relaxed);
                    }
                }
            }
        };
        let block = match mined {
            Ok(Ok(Some(block))) => block,
            Ok(Ok(None)) => continue,
            Ok(Err(error)) => {
                eprintln!("Heartbeat proof-of-work search failed: {error:#}");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            Err(error) => {
                eprintln!("Heartbeat proof-of-work task failed: {error}");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let activated = node
            .lock()
            .await
            .submit_block(block.clone(), unix_time_secs());
        match activated {
            Ok(true) => relay.heartbeat(&block),
            Ok(false) => {}
            Err(error) => eprintln!("submitting mined Heartbeat failed: {error:#}"),
        }
    }
}

async fn run_ledger_miner(
    node: SharedConsensusNode,
    wallet_state: Arc<RwLock<WalletState>>,
    heartbeat_enabled: Arc<AtomicBool>,
    heartbeat_workers: Arc<AtomicUsize>,
    enabled: Arc<AtomicBool>,
    last_ticket_height: Arc<AtomicU64>,
    relay: ConsensusRelay,
) {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let (wallet, preference_path) = {
            let state = wallet_state.read().expect("wallet state lock poisoned");
            let Some(wallet) = state.unlocked.clone() else {
                enabled.store(false, Ordering::Relaxed);
                continue;
            };
            (wallet, consensus_local_state::mining_path(&state.path))
        };
        let signed_candidates = {
            let mut node = node.lock().await;
            match node.candidate_drafts(wallet.public_key()) {
                Ok(drafts) => {
                    let mut accepted = Vec::new();
                    for draft in drafts {
                        let candidate = match wallet.sign_candidate(draft) {
                            Ok(candidate) => candidate,
                            Err(error) => {
                                eprintln!("signing Ledger candidate failed: {error:#}");
                                continue;
                            }
                        };
                        match node.submit_candidate(candidate.clone()) {
                            Ok(true) => accepted.push(candidate),
                            Ok(false) => {}
                            Err(error) => {
                                eprintln!("submitting signed Ledger candidate failed: {error:#}")
                            }
                        }
                    }
                    accepted
                }
                Err(error) => {
                    eprintln!("building signed Ledger candidate failed: {error:#}");
                    Vec::new()
                }
            }
        };
        if !signed_candidates.is_empty() {
            relay.candidates(signed_candidates);
        }
        if !enabled.load(Ordering::Relaxed) {
            continue;
        }
        let mut lottery_seed = [0; 32];
        if getrandom(&mut lottery_seed).is_err() {
            eprintln!("continuous Ledger mining needs secure randomness");
            continue;
        }
        let submission = {
            let mut node = node.lock().await;
            let height = node.status().height;
            let encoded_last = last_ticket_height.load(Ordering::Relaxed);
            let due = encoded_last == 0
                || height
                    >= encoded_last
                        .saturating_sub(1)
                        .saturating_add(LEDGER_TARGET_INTERVAL_HEARTBEATS);
            let pending_tickets = node.pending_tickets();
            let already_pending = pending_tickets
                .iter()
                .any(|ticket| ticket.mining_public_key == wallet.public_key());
            if !due || already_pending {
                None
            } else {
                let optimal_budget = match automatic_ticket_budget(
                    node.chain().tip(),
                    pending_tickets
                        .iter()
                        .map(|ticket| ticket.mining_public_key),
                    Some(wallet.public_key()),
                    LEDGER_TARGET_INTERVAL_HEARTBEATS,
                ) {
                    Ok(budget) => budget,
                    Err(error) => {
                        eprintln!("calculating continuous Ledger budget failed: {error:#}");
                        continue;
                    }
                };
                let minimum_budget = match recommended_ticket_budget(
                    node.chain().tip(),
                    LEDGER_TARGET_INTERVAL_HEARTBEATS,
                ) {
                    Ok(budget) => budget,
                    Err(error) => {
                        eprintln!("calculating continuous Ledger minimum failed: {error:#}");
                        continue;
                    }
                };
                let maximum_budget = match wallet.maximum_consolidating_ticket_budget(
                    node.chain().tip(),
                    &node.reserved_inputs(),
                    1,
                ) {
                    Ok(budget) => budget,
                    Err(error) => {
                        eprintln!("calculating available Ledger budget failed: {error:#}");
                        continue;
                    }
                };
                if maximum_budget < minimum_budget {
                    eprintln!("continuous Ledger ticket skipped: insufficient available balance");
                    continue;
                }
                let budget = optimal_budget.min(maximum_budget);
                match wallet.submit_consolidating_ticket(
                    &mut node,
                    TicketParameters {
                        budget,
                        duration: LEDGER_TARGET_INTERVAL_HEARTBEATS,
                        fee: 1,
                        mining_public_key: wallet.public_key(),
                        lottery_seed,
                    },
                ) {
                    Ok(receipt) => node
                        .pending_ticket(&receipt.id)
                        .cloned()
                        .map(|ticket| (height, ticket)),
                    Err(error) => {
                        eprintln!("continuous Ledger ticket skipped: {error:#}");
                        None
                    }
                }
            }
        };
        let Some((height, ticket)) = submission else {
            continue;
        };
        last_ticket_height.store(height.saturating_add(1), Ordering::Relaxed);
        relay.tickets(vec![ticket]);
        if let Err(error) = consensus_local_state::save_mining_from(&preference_path, || {
            consensus_local_state::MiningPreference {
                enabled: heartbeat_enabled.load(Ordering::Relaxed),
                workers: heartbeat_workers.load(Ordering::Relaxed),
                ledger_enabled: enabled.load(Ordering::Relaxed),
                last_ledger_ticket_height: Some(height),
            }
        }) {
            eprintln!("saving continuous Ledger mining state failed: {error:#}");
        }
    }
}

fn parse_options(arguments: impl IntoIterator<Item = String>) -> Result<Option<Options>> {
    let mut options = Options::default();
    let mut data_dir_configured = false;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "-h" | "--help" => return Ok(None),
            "--network" => {
                options.network = value(&mut arguments, "--network")?
                    .parse()
                    .map_err(anyhow::Error::msg)?;
            }
            "--data-dir" => {
                options.data_dir = PathBuf::from(value(&mut arguments, "--data-dir")?);
                data_dir_configured = true;
            }
            "--http" => {
                options.http_addr = value(&mut arguments, "--http")?
                    .parse()
                    .context("parsing --http socket address")?;
            }
            "--http-host" => {
                let host = value(&mut arguments, "--http-host")?;
                if host.is_empty()
                    || !host
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
                {
                    bail!("--http-host takes a host name without port, such as admin.example.org");
                }
                options.http_hosts.push(host);
            }
            "--wallet-endpoint" => {
                options.wallet_endpoint_addr = Some(
                    value(&mut arguments, "--wallet-endpoint")?
                        .parse()
                        .context("parsing --wallet-endpoint socket address")?,
                );
            }
            "--p2p" => {
                options.p2p_addr = value(&mut arguments, "--p2p")?
                    .parse()
                    .context("parsing --p2p socket address")?;
                options.p2p_addr_configured = true;
            }
            "--bootstrap-peer" => {
                options.bootstrap_peers.push(
                    value(&mut arguments, "--bootstrap-peer")?
                        .parse()
                        .context("parsing --bootstrap-peer address")?,
                );
            }
            "--no-bootstrap-peers" => options.no_bootstrap_peers = true,
            "--peer" => {
                options.peers.push(
                    value(&mut arguments, "--peer")?
                        .parse()
                        .context("parsing --peer socket address")?,
                );
            }
            _ => bail!("unknown option {argument}; use --help"),
        }
    }
    // Testnet keeps its own chain, wallet and settings, so the two networks never mix and a host
    // can run a node of each.
    if options.network == Network::Testnet && !data_dir_configured {
        options.data_dir = options.data_dir.join("testnet");
    }
    if options.no_bootstrap_peers {
        options.bootstrap_peers.clear();
    } else if options.bootstrap_peers.is_empty() {
        options.bootstrap_peers = known_nodes(match options.network {
            Network::Mainnet => KNOWN_NODES,
            Network::Testnet => KNOWN_TESTNET_NODES,
        })?;
    }
    Ok(Some(options))
}

fn value(arguments: &mut impl Iterator<Item = String>, option: &str) -> Result<String> {
    arguments
        .next()
        .with_context(|| format!("{option} requires a value"))
}

fn default_data_dir() -> PathBuf {
    env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .or_else(|| env::var_os("USERPROFILE").filter(|home| !home.is_empty()))
        .map(PathBuf::from)
        .map(|home| home.join(".iuna"))
        .unwrap_or_else(|| PathBuf::from(".iuna"))
}

fn print_help() {
    println!(
        "IUNA node\n\n\
         Usage: iuna [options]\n\n\
         --network NAME    mainnet or testnet (default mainnet)\n\
         --data-dir PATH   Chain and screen-data directory (default ~/.iuna, and\n\
                           ~/.iuna/testnet on testnet)\n\
         --http ADDRESS    Operator HTTP address (default 127.0.0.1:8080)\n\
         --http-host NAME  Host name a non-loopback --http listener answers, such as an\n\
                           ingress name; may be repeated (IP addresses always work)\n\
         --wallet-endpoint ADDRESS  Opt-in public wallet API on a separate listener\n\
         --p2p ADDRESS     P2P listen address (overrides saved public-node settings;\n\
                           default port 9444, or 19444 on testnet)\n\
         --peer ADDRESS    Outbound peer, IP:port or host:port; may be repeated\n\
         --bootstrap-peer ADDRESS  Outbound peer added once to peers.json; may be repeated\n\
                           (default: the nodes in KNOWN_NODES.txt, or\n\
                           KNOWN_TESTNET_NODES.txt on testnet)\n\
         --no-bootstrap-peers  Start without bootstrap peers, as for a private network\n\
         -h, --help        Show this help\n\
\n\
         Environment:\n\
         IUNA_WALLET_PASSWORD  Unlock an existing encrypted wallet\n\
         IUNA_OPERATOR_TOKEN   Enable management API (minimum 32 bytes)\n\
         IUNA_INSECURE_OPERATOR_API=1  Allow unauthenticated management (development only)"
    );
}

fn unix_time_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The binary normally links the production parameters, so check its pinned genesis here.
    /// The explicit `e2e` feature substitutes the fast test network for the live TCP test.
    #[cfg(not(feature = "e2e"))]
    #[test]
    fn production_genesis_is_pinned_at_the_proof_of_work_limit() {
        use iuna::consensus::{MAX_TARGET, Network, pinned_genesis_for};

        for network in Network::ALL {
            let params = network.params();
            let (genesis, state) = pinned_genesis_for(params).unwrap();
            assert_eq!(genesis.hash(), params.genesis_hash);
            assert_eq!(genesis.header.target, MAX_TARGET);
            assert_eq!(state.tip_target, MAX_TARGET);
        }
        // 26 leading zero bits: one ~60-second Heartbeat for a single ~1 MH/s CPU thread.
        assert_eq!(&MAX_TARGET[..4], &[0x00, 0x00, 0x00, 0x3f]);
    }

    #[cfg(feature = "e2e")]
    #[test]
    fn e2e_genesis_uses_the_fast_proof_of_work_limit() {
        use iuna::consensus::{MAX_TARGET, Network, pinned_genesis_for};

        for network in Network::ALL {
            let params = network.params();
            let (genesis, state) = pinned_genesis_for(params).unwrap();
            assert_eq!(genesis.hash(), params.genesis_hash);
            assert_eq!(genesis.header.target, MAX_TARGET);
            assert_eq!(state.tip_target, MAX_TARGET);
        }
        assert_eq!(&MAX_TARGET[..2], &[0x00, 0x0f]);
    }

    #[test]
    fn testnet_keeps_its_own_directory_port_and_bootstrap_nodes() {
        let parse = |arguments: &[&str]| {
            parse_options(arguments.iter().map(|argument| argument.to_string()))
                .unwrap()
                .unwrap()
        };

        let mainnet = parse(&[]);
        let testnet = parse(&["--network", "testnet"]);
        assert_eq!(mainnet.network, Network::Mainnet);
        assert_eq!(testnet.network, Network::Testnet);
        assert_eq!(testnet.data_dir, mainnet.data_dir.join("testnet"));
        assert_eq!(
            testnet.bootstrap_peers,
            known_nodes(KNOWN_TESTNET_NODES).unwrap()
        );
        assert_ne!(testnet.bootstrap_peers, mainnet.bootstrap_peers);

        let explicit = parse(&["--data-dir", "state", "--network", "iuna-testnet"]);
        assert_eq!(explicit.data_dir, PathBuf::from("state"));
        assert_eq!(explicit.network, Network::Testnet);
        assert!(parse_options(["--network".to_owned(), "devnet".to_owned()]).is_err());
    }

    #[test]
    fn options_parse_repeatable_peers_and_listener_addresses() {
        let options = parse_options(
            [
                "--data-dir",
                "state",
                "--http",
                "127.0.0.1:9000",
                "--p2p",
                "127.0.0.1:9001",
                "--wallet-endpoint",
                "127.0.0.1:9004",
                "--peer",
                "127.0.0.1:9002",
                "--peer",
                "127.0.0.1:9003",
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .unwrap()
        .unwrap();

        assert_eq!(options.data_dir, PathBuf::from("state"));
        assert_eq!(options.http_addr.port(), 9000);
        assert_eq!(options.p2p_addr.port(), 9001);
        assert_eq!(options.wallet_endpoint_addr.unwrap().port(), 9004);
        assert_eq!(options.peers.len(), 2);
    }

    #[test]
    fn a_fresh_node_starts_from_the_known_nodes_unless_told_otherwise() {
        let parse = |arguments: &[&str]| {
            parse_options(arguments.iter().map(|argument| argument.to_string()))
                .unwrap()
                .unwrap()
                .bootstrap_peers
                .iter()
                .map(|peer| peer.to_string())
                .collect::<Vec<_>>()
        };

        assert!(parse(&[]).contains(&"iuna.jhx.app:9444".to_owned()));
        assert_eq!(
            parse(&["--bootstrap-peer", "203.0.113.7:9444"]),
            ["203.0.113.7:9444"]
        );
        assert!(parse(&["--no-bootstrap-peers"]).is_empty());
        assert_eq!(
            known_nodes("# comment\n\n  one.example:1  \n").unwrap(),
            ["one.example:1".parse::<PeerAddress>().unwrap()]
        );
    }

    #[test]
    fn a_damaged_ui_database_is_rebuilt_instead_of_stopping_the_node() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ui.sqlite3");
        std::fs::write(&path, vec![0x5a; 8192]).unwrap();
        let chain = iuna::consensus::Chain::from_genesis().unwrap();

        let store = open_ui_store(&path, &chain).unwrap();

        assert_eq!(store.status().unwrap().unwrap().height, 0);
    }

    #[test]
    fn a_data_directory_serves_one_node_at_a_time() {
        let directory = tempfile::tempdir().unwrap();
        let held = lock_data_dir(directory.path()).unwrap();
        let error = lock_data_dir(directory.path()).unwrap_err();
        assert!(error.to_string().contains("already using"), "{error:#}");
        drop(held);
        lock_data_dir(directory.path()).unwrap();
    }

    #[test]
    fn missing_and_unknown_options_fail_closed() {
        assert!(parse_options(["--http".to_owned()]).is_err());
        assert!(parse_options(["--wallet-endpoint".to_owned()]).is_err());
        assert!(parse_options(["--http-host".to_owned()]).is_err());
        for host in ["", "admin.example:443", "https://admin.example", "a b"] {
            assert!(
                parse_options(["--http-host".to_owned(), host.to_owned()]).is_err(),
                "{host}"
            );
        }
        let options = parse_options(
            [
                "--http-host",
                "admin.example",
                "--http-host",
                "other.example",
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .unwrap()
        .unwrap();
        assert_eq!(options.http_hosts, ["admin.example", "other.example"]);
        assert!(parse_options(["--mystery".to_owned()]).is_err());
    }

    #[test]
    fn operator_tokens_have_a_strict_minimum_length() {
        assert!(operator_token_hash("short").is_err());
        assert!(operator_token_hash("0123456789abcdef0123456789abcdef").is_ok());
    }
}
