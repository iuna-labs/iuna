//! Small JSON files in the data directory for node-local state that is not consensus data:
//! the pending mempool, the operator's mining, P2P and pool preferences, and what the pool owes
//! its FPPS miners.

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    app::pool_policy::{
        DEFAULT_DAILY_LOSS_LIMIT, DEFAULT_PAYOUT_THRESHOLD, MIN_PAYOUT_THRESHOLD, PoolLedger,
        PoolMode, default_stratum_port,
    },
    consensus::{
        Amount, ChainParams, REWARD_SHARE_DENOMINATOR, Sidecar, TicketTransaction, Transaction,
        UNITS_PER_IUNA, chain_params,
    },
};

/// A mempool snapshot is rebuilt from at most this many bytes; anything larger is ignored.
const MAX_MEMPOOL_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PREFERENCE_FILE_BYTES: u64 = 4 * 1024;
const MAX_LEGACY_CONFIG_FILE_BYTES: u64 = 1024 * 1024;
/// Every address that ever earned a share has an account, so this allows for many.
const MAX_POOL_LEDGER_FILE_BYTES: u64 = 16 * 1024 * 1024;
const INSTANCE_ID_BYTES: usize = 16;
static MINING_WRITE_LOCK: Mutex<()> = Mutex::new(());
static P2P_WRITE_LOCK: Mutex<()> = Mutex::new(());
static POOL_WRITE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct MempoolSnapshot {
    pub transactions: Vec<Transaction>,
    pub tickets: Vec<TicketTransaction>,
    #[serde(default)]
    pub candidates: Vec<Sidecar>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MiningPreference {
    pub enabled: bool,
    pub workers: usize,
    #[serde(default)]
    pub ledger_enabled: bool,
    #[serde(default)]
    pub last_ledger_ticket_height: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct P2pPreference {
    pub public_enabled: bool,
    pub bind_port: u16,
    #[serde(default)]
    pub public_address: Option<String>,
}

impl Default for P2pPreference {
    fn default() -> Self {
        Self::for_network(chain_params())
    }
}

impl P2pPreference {
    /// A private listener on the network's own port.
    pub fn for_network(params: &ChainParams) -> Self {
        Self {
            public_enabled: false,
            bind_port: params.p2p_port,
            public_address: None,
        }
    }
}

/// The operator's mining pool: whether its Stratum port is open, on which port, how it pays and
/// what it keeps.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PoolPreference {
    pub enabled: bool,
    pub port: u16,
    #[serde(default)]
    pub mode: PoolMode,
    /// The node's share of each pool block's Heartbeat payout, in basis points; 0 keeps nothing.
    pub fee_basis_points: u16,
    /// FPPS pays a miner once it is owed this many units.
    #[serde(default = "default_payout_threshold")]
    pub payout_threshold: Amount,
    /// What FPPS payouts may exceed the earnings of the pool's blocks by in 24 hours, in units;
    /// `None` pays whatever is owed.
    #[serde(default = "default_daily_loss_limit")]
    pub daily_loss_limit: Option<Amount>,
    /// The port of the public status page while the pool is open; none keeps it off.
    #[serde(default)]
    pub stats_port: Option<u16>,
}

fn default_payout_threshold() -> Amount {
    DEFAULT_PAYOUT_THRESHOLD
}

fn default_daily_loss_limit() -> Option<Amount> {
    Some(DEFAULT_DAILY_LOSS_LIMIT)
}

impl Default for PoolPreference {
    fn default() -> Self {
        Self::for_network(chain_params())
    }
}

impl PoolPreference {
    /// A closed pool on the network's default Stratum port, without a fee.
    pub fn for_network(params: &ChainParams) -> Self {
        Self {
            enabled: false,
            port: default_stratum_port(params.network),
            mode: PoolMode::Solo,
            fee_basis_points: 0,
            payout_threshold: DEFAULT_PAYOUT_THRESHOLD,
            daily_loss_limit: default_daily_loss_limit(),
            stats_port: None,
        }
    }

    /// The status page's port while it should be served.
    pub fn open_stats_port(&self) -> Option<u16> {
        self.stats_port.filter(|_| self.enabled)
    }

    pub fn validate(self) -> Result<Self> {
        if self.port == 0 {
            anyhow::bail!("pool port must be between 1 and 65535");
        }
        if self.stats_port == Some(0) {
            anyhow::bail!("status page port must be between 1 and 65535");
        }
        if self.stats_port == Some(self.port) {
            anyhow::bail!("the status page port must differ from the pool port");
        }
        if self.fee_basis_points > REWARD_SHARE_DENOMINATOR {
            anyhow::bail!("pool fee must be between 0% and 100%");
        }
        if self.payout_threshold < MIN_PAYOUT_THRESHOLD {
            anyhow::bail!(
                "pool payout threshold must be at least {} IUNA",
                MIN_PAYOUT_THRESHOLD as f64 / UNITS_PER_IUNA as f64
            );
        }
        if self
            .daily_loss_limit
            .is_some_and(|limit| limit < MIN_PAYOUT_THRESHOLD)
        {
            anyhow::bail!(
                "daily loss limit must be at least {} IUNA",
                MIN_PAYOUT_THRESHOLD as f64 / UNITS_PER_IUNA as f64
            );
        }
        Ok(self)
    }
}

pub fn pool_path(data_dir: &Path) -> PathBuf {
    data_dir.join("pool.json")
}

pub fn load_pool(data_dir: &Path) -> Result<PoolPreference> {
    read_json::<PoolPreference>(&pool_path(data_dir), MAX_PREFERENCE_FILE_BYTES)?
        .map_or_else(|| Ok(PoolPreference::default()), PoolPreference::validate)
}

pub fn save_pool(path: &Path, preference: &PoolPreference) -> Result<()> {
    let _guard = POOL_WRITE_LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("pool preference lock poisoned"))?;
    write_json(path, &preference.validate()?)
}

/// Lives next to `pool.json`, which is how the pool knows the data directory.
pub fn pool_ledger_path(pool_path: &Path) -> PathBuf {
    pool_path.with_file_name("pool-ledger.json")
}

pub fn load_pool_ledger(path: &Path) -> Result<PoolLedger> {
    Ok(read_json(path, MAX_POOL_LEDGER_FILE_BYTES)?.unwrap_or_default())
}

pub fn save_pool_ledger(path: &Path, ledger: &PoolLedger) -> Result<()> {
    write_json(path, ledger)
}

pub fn mempool_path(data_dir: &Path) -> PathBuf {
    data_dir.join("mempool.json")
}

/// Lives next to `wallet.json`, which is how the HTTP adapter knows the data directory.
pub fn mining_path(wallet_path: &Path) -> PathBuf {
    wallet_path.with_file_name("mining.json")
}

pub fn p2p_path(data_dir: &Path) -> PathBuf {
    data_dir.join("p2p.json")
}

/// Returns a stable, non-secret identifier for this data directory.
///
/// The browser uses it to remember Initial Setup per node instead of per URL. Replacing a node's
/// data directory therefore cannot accidentally inherit another node's completed setup flag.
pub fn load_or_create_instance_id(data_dir: &Path) -> Result<String> {
    let path = data_dir.join("instance-id");
    match fs::read_to_string(&path) {
        Ok(value) => {
            let value = value.trim();
            if value.len() == INSTANCE_ID_BYTES * 2
                && value.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return Ok(value.to_ascii_lowercase());
            }
            anyhow::bail!(
                "{} does not contain a valid node instance ID",
                path.display()
            );
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    }

    let mut bytes = [0_u8; INSTANCE_ID_BYTES];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| anyhow::anyhow!("generating node instance ID failed: {error}"))?;
    let value = bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    write_atomically(&path, value.as_bytes())?;
    Ok(value)
}

pub fn load_mempool(path: &Path) -> Result<MempoolSnapshot> {
    Ok(read_json(path, MAX_MEMPOOL_FILE_BYTES)?.unwrap_or_default())
}

pub fn save_mempool(path: &Path, snapshot: &MempoolSnapshot) -> Result<()> {
    write_json(path, snapshot)
}

pub fn load_mining(path: &Path) -> Result<Option<MiningPreference>> {
    read_json(path, MAX_PREFERENCE_FILE_BYTES)
}

pub fn save_mining(path: &Path, preference: MiningPreference) -> Result<()> {
    save_mining_from(path, || preference)
}

/// Serializes preference snapshots and builds them while holding the write lock, so concurrent
/// miner and operator updates cannot overwrite a newer toggle with stale atomic state.
pub fn save_mining_from(path: &Path, preference: impl FnOnce() -> MiningPreference) -> Result<()> {
    let _guard = MINING_WRITE_LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("mining preference lock poisoned"))?;
    write_json(path, &preference())
}

/// Loads the current P2P preference. On the first 0.5+ run, recover the values that 0.5 archived
/// in `config.json.backup` instead of making an existing public-node operator type them again.
pub fn load_p2p(data_dir: &Path) -> Result<P2pPreference> {
    load_p2p_for(data_dir, chain_params())
}

/// [`load_p2p`] for the given network; the node binds the port this returns unless `--p2p` says
/// otherwise.
pub fn load_p2p_for(data_dir: &Path, params: &ChainParams) -> Result<P2pPreference> {
    let path = p2p_path(data_dir);
    if let Some(preference) = read_json(&path, MAX_PREFERENCE_FILE_BYTES)? {
        return validate_p2p(preference);
    }
    let legacy = data_dir.join("config.json.backup");
    let Some(value) = read_json::<serde_json::Value>(&legacy, MAX_LEGACY_CONFIG_FILE_BYTES)? else {
        return Ok(P2pPreference::for_network(params));
    };
    let public_address = value
        .get("p2p_announce_addr")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    validate_p2p(P2pPreference {
        public_enabled: value
            .get("p2p_accept_inbound")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(public_address.is_some()),
        bind_port: value
            .get("p2p_bind_port")
            .and_then(serde_json::Value::as_u64)
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port > 0)
            .unwrap_or(params.p2p_port),
        public_address,
    })
}

fn validate_p2p(preference: P2pPreference) -> Result<P2pPreference> {
    if preference.bind_port == 0 {
        anyhow::bail!("P2P bind port must be between 1 and 65535");
    }
    if let Some(address) = &preference.public_address {
        address
            .parse::<std::net::SocketAddr>()
            .with_context(|| format!("invalid public P2P address {address}"))?;
    }
    Ok(preference)
}

pub fn save_p2p(path: &Path, preference: &P2pPreference) -> Result<()> {
    let _guard = P2P_WRITE_LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("P2P preference lock poisoned"))?;
    write_json(path, preference)
}

fn read_json<T: DeserializeOwned>(path: &Path, limit: u64) -> Result<Option<T>> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.len() > limit => {
            anyhow::bail!("{} exceeds {limit} bytes", path.display())
        }
        Ok(_) => {
            let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
            serde_json::from_slice(&bytes)
                .map(Some)
                .with_context(|| format!("decoding {}", path.display()))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    write_atomically(path, &serde_json::to_vec(value)?)
}

/// Replaces `path` so that a crash or power loss leaves either the old or the new contents. The
/// data is synced before the rename and the directory after it; without that a file can come
/// back empty, and these files then silently fall back to defaults. Each write has its own
/// temporary file, so two writers never interleave in one.
pub fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let temporary = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let written = fs::File::create(&temporary)
        .and_then(|mut file| file.write_all(bytes).and_then(|()| file.sync_all()))
        .with_context(|| format!("writing {}", temporary.display()))
        .and_then(|()| {
            fs::rename(&temporary, path).with_context(|| format!("replacing {}", path.display()))
        });
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written?;
    #[cfg(unix)]
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::File::open(parent)
            .and_then(|directory| directory.sync_all())
            .with_context(|| format!("syncing {}", parent.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_files_mean_empty_state_and_values_roundtrip() {
        let directory = tempfile::tempdir().unwrap();
        let mempool = mempool_path(directory.path());
        assert!(load_mempool(&mempool).unwrap().transactions.is_empty());
        save_mempool(&mempool, &MempoolSnapshot::default()).unwrap();
        assert!(load_mempool(&mempool).unwrap().tickets.is_empty());

        let mining = mining_path(&directory.path().join("wallet.json"));
        assert_eq!(load_mining(&mining).unwrap(), None);
        let preference = MiningPreference {
            enabled: true,
            workers: 3,
            ledger_enabled: true,
            last_ledger_ticket_height: Some(40),
        };
        save_mining(&mining, preference).unwrap();
        assert_eq!(load_mining(&mining).unwrap(), Some(preference));

        let p2p = p2p_path(directory.path());
        assert_eq!(
            load_p2p(directory.path()).unwrap(),
            P2pPreference::default()
        );
        // Without --p2p or saved settings, each network listens on its own port, also when only
        // an archived 0.5 configuration exists.
        let fresh = tempfile::tempdir().unwrap();
        for (params, port) in [
            (&crate::consensus::MAINNET, 9444),
            (&crate::consensus::TESTNET, 19444),
        ] {
            assert_eq!(load_p2p_for(fresh.path(), params).unwrap().bind_port, port);
        }
        std::fs::write(
            fresh.path().join("config.json.backup"),
            r#"{"p2p_accept_inbound":true}"#,
        )
        .unwrap();
        let archived = load_p2p_for(fresh.path(), &crate::consensus::TESTNET).unwrap();
        assert!(archived.public_enabled);
        assert_eq!(archived.bind_port, 19444);
        let public = P2pPreference {
            public_enabled: true,
            bind_port: 9555,
            public_address: Some("203.0.113.10:9444".to_owned()),
        };
        save_p2p(&p2p, &public).unwrap();
        assert_eq!(load_p2p(directory.path()).unwrap(), public);

        let instance_id = load_or_create_instance_id(directory.path()).unwrap();
        assert_eq!(instance_id.len(), INSTANCE_ID_BYTES * 2);
        assert_eq!(
            load_or_create_instance_id(directory.path()).unwrap(),
            instance_id
        );

        fs::write(&mining, "not json").unwrap();
        assert!(load_mining(&mining).is_err());
    }

    #[test]
    fn recovers_pre_0_5_public_node_settings_from_the_archived_config() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("config.json.backup"),
            r#"{"p2p_accept_inbound":true,"p2p_bind_port":9555,"p2p_announce_addr":"203.0.113.10:9444"}"#,
        )
        .unwrap();

        assert_eq!(
            load_p2p(directory.path()).unwrap(),
            P2pPreference {
                public_enabled: true,
                bind_port: 9555,
                public_address: Some("203.0.113.10:9444".to_owned()),
            }
        );
    }
}
