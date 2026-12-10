//! Rebuildable screen-data projection for one iuna network.
//!
//! Consensus blocks remain in the chain database. This adapter writes only derived rows to the
//! separately configured UI database and can replace an abandoned suffix without touching other
//! UI tables.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::{
    adapters::consensus_http::{block_detail_view, decode_hex_32, ledger_winner_public_key},
    consensus::{Chain, Hash, address_from_public_key, block_payouts, heartbeat_payout_outputs},
};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS consensus_ui_status (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    height INTEGER NOT NULL,
    tip_hash TEXT NOT NULL,
    ledger_blocks INTEGER NOT NULL,
    minted INTEGER NOT NULL,
    tracked_tickets INTEGER NOT NULL,
    utxos INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS consensus_ui_block_details (
    height INTEGER PRIMARY KEY,
    block_hash TEXT NOT NULL UNIQUE,
    detail_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS consensus_ui_heartbeats (
    height INTEGER PRIMARY KEY,
    block_hash TEXT NOT NULL UNIQUE,
    parent_hash TEXT,
    timestamp INTEGER NOT NULL,
    miner_public_key TEXT NOT NULL,
    target TEXT NOT NULL,
    ticket_count INTEGER NOT NULL,
    has_ledger_block INTEGER NOT NULL,
    ledger_transaction_count INTEGER NOT NULL,
    cumulative_ledger_transactions INTEGER NOT NULL DEFAULT 0,
    ticket_budget INTEGER NOT NULL DEFAULT 0,
    heartbeat_bytes INTEGER NOT NULL DEFAULT 0,
    chain_bytes INTEGER NOT NULL DEFAULT 0,
    interval_seconds INTEGER,
    minted INTEGER NOT NULL DEFAULT 0,
    utxos INTEGER NOT NULL DEFAULT 0,
    tracked_tickets INTEGER NOT NULL DEFAULT 0,
    ledger_blocks INTEGER NOT NULL DEFAULT 0,
    active_tickets INTEGER NOT NULL DEFAULT 0,
    ticket_weight INTEGER NOT NULL DEFAULT 0,
    ledger_miner_public_key TEXT,
    heartbeat_reward INTEGER NOT NULL DEFAULT 0,
    ledger_reward INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS consensus_ui_tickets (
    height INTEGER NOT NULL,
    ticket_id TEXT NOT NULL,
    mining_public_key TEXT NOT NULL,
    budget INTEGER NOT NULL,
    fee INTEGER NOT NULL,
    PRIMARY KEY(height, ticket_id)
);
CREATE INDEX IF NOT EXISTS consensus_ui_tickets_by_key
    ON consensus_ui_tickets(mining_public_key, height);
"#;

/// The browser draws at most 300 points per chart. A little extra source detail lets its
/// min/max bucketing retain short spikes without sending the whole chain over the local API.
const MAX_METRIC_ROWS: u64 = 600;

const HEARTBEAT_METRIC_COLUMNS: &[(&str, &str)] = &[
    (
        "cumulative_ledger_transactions",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    ("ticket_budget", "INTEGER NOT NULL DEFAULT 0"),
    ("heartbeat_bytes", "INTEGER NOT NULL DEFAULT 0"),
    ("chain_bytes", "INTEGER NOT NULL DEFAULT 0"),
    ("interval_seconds", "INTEGER"),
    ("minted", "INTEGER NOT NULL DEFAULT 0"),
    ("utxos", "INTEGER NOT NULL DEFAULT 0"),
    ("tracked_tickets", "INTEGER NOT NULL DEFAULT 0"),
    ("ledger_blocks", "INTEGER NOT NULL DEFAULT 0"),
    ("active_tickets", "INTEGER NOT NULL DEFAULT 0"),
    ("ticket_weight", "INTEGER NOT NULL DEFAULT 0"),
    ("ledger_miner_public_key", "TEXT"),
    ("heartbeat_reward", "INTEGER NOT NULL DEFAULT 0"),
    ("ledger_reward", "INTEGER NOT NULL DEFAULT 0"),
];

#[derive(Clone, Debug)]
pub struct ConsensusUiStore {
    path: PathBuf,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct UiStatus {
    pub height: u64,
    pub tip_hash: String,
    pub ledger_blocks: u64,
    pub minted: u64,
    pub tracked_tickets: usize,
    pub utxos: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct UiHeartbeat {
    pub height: u64,
    pub block_hash: String,
    pub parent_hash: Option<String>,
    pub timestamp: u64,
    pub miner_public_key: String,
    /// The address paid by the Heartbeat reward, derived from `miner_public_key` when read.
    #[serde(default)]
    pub miner_address: Option<String>,
    /// The winning ticket's mining key, for Heartbeats carrying a Ledger block.
    pub ledger_miner_public_key: Option<String>,
    /// The address paid by the Ledger reward, derived from `ledger_miner_public_key` when read.
    #[serde(default)]
    pub ledger_miner_address: Option<String>,
    pub target: String,
    pub ticket_count: usize,
    pub has_ledger_block: bool,
    pub ledger_transaction_count: usize,
    pub ticket_budget: u64,
    pub heartbeat_bytes: u64,
    pub chain_bytes: u64,
    pub interval_seconds: Option<u64>,
    pub minted: u64,
    pub utxos: usize,
    pub tracked_tickets: usize,
    pub ledger_blocks: u64,
    pub active_tickets: usize,
    pub ticket_weight: u64,
}

/// Compact projection used only by Metrics. Chain identity and miner fields make a full
/// `UiHeartbeat` more than twice as large and none of them are used by the charts.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct UiMetric {
    pub height: u64,
    pub timestamp: u64,
    pub target: String,
    pub has_ledger_block: bool,
    pub ledger_transaction_count: usize,
    pub cumulative_ledger_transactions: u64,
    pub heartbeat_bytes: u64,
    pub chain_bytes: u64,
    pub interval_seconds: Option<u64>,
    pub minted: u64,
    pub utxos: usize,
    pub ledger_blocks: u64,
    pub active_tickets: usize,
    pub ticket_weight: u64,
}

/// A wallet's rewards from one block.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WalletRewards {
    pub heartbeat: u64,
    pub ledger: u64,
}

/// What one mining key earned and spent within a window of projected Heartbeats. Ticket spend is
/// counted at inclusion, though the budget pays out over the ticket's lifecycle.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct UiMiningSummary {
    pub from_height: Option<u64>,
    pub to_height: Option<u64>,
    pub from_timestamp: Option<u64>,
    pub to_timestamp: Option<u64>,
    pub heartbeats: u64,
    pub ledger_blocks: u64,
    pub heartbeat_blocks: u64,
    pub heartbeat_rewards: u64,
    pub ledger_wins: u64,
    pub ledger_rewards: u64,
    pub tickets: u64,
    pub ticket_budget: u64,
    pub ticket_fees: u64,
}

/// One mining key's blocks and rewards within a leaderboard window.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct UiMinerRank {
    pub address: String,
    pub blocks: u64,
    pub rewards: u64,
}

/// Heartbeat and Ledger mining ranked over a window of projected Heartbeats. Genesis is left out:
/// its key is public and nobody mined it.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct UiLeaderboards {
    pub from_height: Option<u64>,
    pub to_height: Option<u64>,
    pub from_timestamp: Option<u64>,
    pub to_timestamp: Option<u64>,
    pub heartbeats: u64,
    pub ledger_blocks: u64,
    pub heartbeat_rewards: u64,
    pub ledger_rewards: u64,
    pub heartbeat_miner_count: u64,
    pub ledger_winner_count: u64,
    pub heartbeat_miners: Vec<UiMinerRank>,
    pub ledger_winners: Vec<UiMinerRank>,
}

impl ConsensusUiStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let connection = Connection::open(&path)
            .with_context(|| format!("opening UI database {}", path.display()))?;
        // A database projected before the ticket table existed has no ticket rows for its blocks.
        let had_ticket_table = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master \
             WHERE type = 'table' AND name = 'consensus_ui_tickets')",
            [],
            |row| row.get::<_, bool>(0),
        )?;
        connection
            .execute_batch(SCHEMA)
            .context("creating UI schema")?;
        let added_columns = migrate_schema(&connection)?;
        discard_stale_rows(&connection, added_columns || !had_ticket_table)?;
        Ok(Self { path })
    }

    pub fn project(&self, chain: &Chain) -> Result<()> {
        let batch = self.prepare_projection(chain)?;
        self.apply_projection(&batch)
    }

    /// Reads the chain, so it runs under the node lock. It only reads SQLite.
    pub fn prepare_projection(&self, chain: &Chain) -> Result<ProjectionBatch> {
        self.with_connection_mut(|connection| {
            let transaction = connection
                .transaction()
                .context("starting UI projection read")?;
            prepare_projection(&transaction, chain)
        })
    }

    /// Writes a prepared batch. It waits for a disk commit, so run it outside the node lock.
    pub fn apply_projection(&self, batch: &ProjectionBatch) -> Result<()> {
        self.with_connection_mut(|connection| {
            let transaction = connection.transaction().context("starting UI projection")?;
            apply_projection(&transaction, batch)?;
            transaction.commit().context("committing UI projection")
        })
    }

    /// The summary and stored detail of one projected Heartbeat.
    pub fn projected_block(&self, block_hash: &str) -> Result<Option<(UiHeartbeat, String)>> {
        self.with_connection(|connection| {
            let summary = connection
                .query_row(
                    &format!(
                        "SELECT {HEARTBEAT_SUMMARY_COLUMNS} FROM consensus_ui_heartbeats \
                         WHERE block_hash = ?1"
                    ),
                    [block_hash],
                    decode_heartbeat,
                )
                .optional()
                .context("reading Heartbeat summary")?;
            let Some(summary) = summary else {
                return Ok(None);
            };
            let detail: Option<String> = connection
                .query_row(
                    "SELECT detail_json FROM consensus_ui_block_details WHERE block_hash = ?1",
                    [block_hash],
                    |row| row.get(0),
                )
                .optional()
                .context("reading block detail")?;
            Ok(detail.map(|detail| (summary, detail)))
        })
    }

    /// The serialized `BlockDetailView` of a projected block.
    pub fn block_detail(&self, block_hash: &str) -> Result<Option<String>> {
        self.with_connection(|connection| {
            connection
                .query_row(
                    "SELECT detail_json FROM consensus_ui_block_details WHERE block_hash = ?1",
                    [block_hash],
                    |row| row.get(0),
                )
                .optional()
                .context("reading block detail")
        })
    }

    pub fn status(&self) -> Result<Option<UiStatus>> {
        self.with_connection(|connection| {
            connection
                .query_row(
                    "SELECT height, tip_hash, ledger_blocks, minted, tracked_tickets, utxos \
                     FROM consensus_ui_status WHERE id = 1",
                    [],
                    |row| {
                        Ok(UiStatus {
                            height: row.get(0)?,
                            tip_hash: row.get(1)?,
                            ledger_blocks: row.get(2)?,
                            minted: row.get(3)?,
                            tracked_tickets: row.get(4)?,
                            utxos: row.get(5)?,
                        })
                    },
                )
                .optional()
                .context("reading UI status")
        })
    }

    pub fn heartbeats_before(
        &self,
        before_height: Option<u64>,
        limit: usize,
    ) -> Result<Vec<UiHeartbeat>> {
        // Two statements instead of `?2 IS NULL OR height < ?2`: SQLite cannot use the primary key
        // for that form, so each page would scan every row above it and get slower the further
        // back it reads. As a plain range every page is one index seek, at any chain length.
        let limit = limit.min(10_000);
        self.with_connection(|connection| {
            let rows = match before_height {
                Some(height) => {
                    let mut statement = connection
                        .prepare(&heartbeats_before_query(true))
                        .context("preparing heartbeat query")?;
                    let height = i64::try_from(height).unwrap_or(i64::MAX);
                    statement
                        .query_map(params![limit, height], decode_heartbeat)
                        .context("querying heartbeats")?
                        .collect::<rusqlite::Result<Vec<_>>>()
                }
                None => {
                    let mut statement = connection
                        .prepare(&heartbeats_before_query(false))
                        .context("preparing heartbeat query")?;
                    statement
                        .query_map(params![limit], decode_heartbeat)
                        .context("querying heartbeats")?
                        .collect::<rusqlite::Result<Vec<_>>>()
                }
            };
            rows.context("decoding heartbeat rows")
        })
    }

    /// What `public_key` earned in the newest `heartbeats` blocks, by block hash. The rewards are
    /// computed once at projection, so reading them never replays a block.
    pub fn wallet_rewards(
        &self,
        public_key: &str,
        heartbeats: u64,
    ) -> Result<BTreeMap<String, WalletRewards>> {
        self.wallet_rewards_before(public_key, None, heartbeats)
    }

    /// What `public_key` earned in the `heartbeats` blocks immediately before `before_height`.
    /// With no cursor the page ends at the projected tip.
    pub fn wallet_rewards_before(
        &self,
        public_key: &str,
        before_height: Option<u64>,
        heartbeats: u64,
    ) -> Result<BTreeMap<String, WalletRewards>> {
        self.with_connection(|connection| {
            let mut statement = connection.prepare(
                "WITH boundary(value) AS ( \
                   SELECT COALESCE(?2, COALESCE(MAX(height), -1) + 1) \
                   FROM consensus_ui_heartbeats \
                 ) \
                 SELECT block_hash, miner_public_key = ?1, ledger_miner_public_key IS ?1, \
                 heartbeat_reward, ledger_reward \
                 FROM consensus_ui_heartbeats, boundary \
                 WHERE height < boundary.value AND height >= boundary.value - ?3 \
                 AND (miner_public_key = ?1 OR ledger_miner_public_key = ?1)",
            )?;
            statement
                .query_map(params![public_key, before_height, heartbeats], |row| {
                    let (mined, won) = (row.get::<_, bool>(1)?, row.get::<_, bool>(2)?);
                    Ok((
                        row.get::<_, String>(0)?,
                        WalletRewards {
                            heartbeat: if mined { row.get(3)? } else { 0 },
                            ledger: if won { row.get(4)? } else { 0 },
                        },
                    ))
                })?
                .collect::<rusqlite::Result<_>>()
                .context("decoding wallet rewards")
        })
    }

    /// The stored `BlockDetailView` JSON of the page `wallet_rewards_before` reads. Wallet
    /// history takes old input values from here instead of rebuilding a state.
    pub fn block_details_before(
        &self,
        before_height: Option<u64>,
        heartbeats: u64,
    ) -> Result<Vec<String>> {
        self.with_connection(|connection| {
            let mut statement = connection.prepare(
                "WITH boundary(value) AS ( \
                   SELECT COALESCE(?1, COALESCE(MAX(height), -1) + 1) \
                   FROM consensus_ui_heartbeats \
                 ) \
                 SELECT detail_json FROM consensus_ui_block_details, boundary \
                 WHERE height < boundary.value AND height >= boundary.value - ?2",
            )?;
            statement
                .query_map(params![before_height, heartbeats], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()
                .context("reading block details")
        })
    }

    /// Rankings over the newest `heartbeats` projected Heartbeats, or the whole chain with `None`.
    /// Each list keeps the `limit` keys with the most blocks.
    pub fn leaderboards(&self, heartbeats: Option<u64>, limit: usize) -> Result<UiLeaderboards> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.with_connection(|connection| {
            let tip = connection.query_row(
                "SELECT MAX(height) FROM consensus_ui_heartbeats",
                [],
                |row| row.get::<_, Option<u64>>(0),
            )?;
            let Some(tip) = tip.filter(|tip| *tip > 0) else {
                return Ok(UiLeaderboards::default());
            };
            let from = heartbeats
                .map_or(0, |count| (tip + 1).saturating_sub(count))
                .max(1);
            let mut board = connection.query_row(
                "SELECT COUNT(*), COALESCE(SUM(has_ledger_block), 0), \
                 COALESCE(SUM(heartbeat_reward), 0), COALESCE(SUM(ledger_reward), 0), \
                 COUNT(DISTINCT miner_public_key), COUNT(DISTINCT ledger_miner_public_key), \
                 MIN(timestamp), MAX(timestamp) \
                 FROM consensus_ui_heartbeats WHERE height >= ?1",
                params![from],
                |row| {
                    Ok(UiLeaderboards {
                        from_height: Some(from),
                        to_height: Some(tip),
                        heartbeats: row.get(0)?,
                        ledger_blocks: row.get(1)?,
                        heartbeat_rewards: row.get(2)?,
                        ledger_rewards: row.get(3)?,
                        heartbeat_miner_count: row.get(4)?,
                        ledger_winner_count: row.get(5)?,
                        from_timestamp: row.get(6)?,
                        to_timestamp: row.get(7)?,
                        heartbeat_miners: Vec::new(),
                        ledger_winners: Vec::new(),
                    })
                },
            )?;
            let ranks = |key: &str, reward: &str| -> Result<Vec<UiMinerRank>> {
                let mut statement = connection.prepare(&format!(
                    "SELECT {key}, COUNT(*) AS blocks, SUM({reward}) AS rewards \
                     FROM consensus_ui_heartbeats WHERE height >= ?1 AND {key} IS NOT NULL \
                     GROUP BY {key} ORDER BY blocks DESC, rewards DESC, {key} LIMIT ?2"
                ))?;
                let rows = statement
                    .query_map(params![from, limit], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, u64>(1)?,
                            row.get::<_, u64>(2)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .context("decoding leaderboard rows")?;
                Ok(rows
                    .into_iter()
                    .filter_map(|(public_key, blocks, rewards)| {
                        Some(UiMinerRank {
                            address: address_hex(&public_key)?,
                            blocks,
                            rewards,
                        })
                    })
                    .collect())
            };
            board.heartbeat_miners = ranks("miner_public_key", "heartbeat_reward")?;
            board.ledger_winners = ranks("ledger_miner_public_key", "ledger_reward")?;
            Ok(board)
        })
    }

    /// What `public_key` earned by Heartbeat and Ledger mining and spent on tickets over the
    /// newest `heartbeats` projected Heartbeats, or the whole chain with `None`. Genesis is left
    /// out, as in the leaderboards: nobody mined it.
    pub fn mining_summary(
        &self,
        public_key: &str,
        heartbeats: Option<u64>,
    ) -> Result<UiMiningSummary> {
        self.with_connection(|connection| {
            let tip = connection.query_row(
                "SELECT MAX(height) FROM consensus_ui_heartbeats",
                [],
                |row| row.get::<_, Option<u64>>(0),
            )?;
            let Some(tip) = tip.filter(|tip| *tip > 0) else {
                return Ok(UiMiningSummary::default());
            };
            let from = heartbeats
                .map_or(0, |count| (tip + 1).saturating_sub(count))
                .max(1);
            let mut summary = connection.query_row(
                "SELECT COUNT(*), COALESCE(SUM(has_ledger_block), 0), \
                 COALESCE(SUM(miner_public_key = ?2), 0), \
                 COALESCE(SUM(CASE WHEN miner_public_key = ?2 THEN heartbeat_reward END), 0), \
                 COALESCE(SUM(ledger_miner_public_key IS ?2), 0), \
                 COALESCE(SUM(CASE WHEN ledger_miner_public_key IS ?2 THEN ledger_reward END), 0), \
                 MIN(timestamp), MAX(timestamp) \
                 FROM consensus_ui_heartbeats WHERE height >= ?1",
                params![from, public_key],
                |row| {
                    Ok(UiMiningSummary {
                        from_height: Some(from),
                        to_height: Some(tip),
                        heartbeats: row.get(0)?,
                        ledger_blocks: row.get(1)?,
                        heartbeat_blocks: row.get(2)?,
                        heartbeat_rewards: row.get(3)?,
                        ledger_wins: row.get(4)?,
                        ledger_rewards: row.get(5)?,
                        from_timestamp: row.get(6)?,
                        to_timestamp: row.get(7)?,
                        ..UiMiningSummary::default()
                    })
                },
            )?;
            (summary.tickets, summary.ticket_budget, summary.ticket_fees) = connection.query_row(
                "SELECT COUNT(*), COALESCE(SUM(budget), 0), COALESCE(SUM(fee), 0) \
                 FROM consensus_ui_tickets WHERE mining_public_key = ?2 AND height >= ?1",
                params![from, public_key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            Ok(summary)
        })
    }

    pub fn metrics(&self, limit: Option<usize>) -> Result<Vec<UiMetric>> {
        self.metric_rows(limit, MAX_METRIC_ROWS)
    }

    /// Without a limit the whole chain is thinned to about `max_rows` evenly spaced Heartbeats plus
    /// the newest one, so the response stays bounded however long the chain gets.
    fn metric_rows(&self, limit: Option<usize>, max_rows: u64) -> Result<Vec<UiMetric>> {
        let limit = limit
            .map(|value| i64::try_from(value).unwrap_or(i64::MAX))
            .unwrap_or(i64::MAX);
        self.with_connection(|connection| {
            let total = connection.query_row(
                "SELECT COUNT(*) FROM consensus_ui_heartbeats",
                [],
                |row| row.get::<_, u64>(0),
            )?;
            let step = if limit == i64::MAX {
                total.div_ceil(max_rows).max(1)
            } else {
                1
            };
            let mut statement = connection.prepare(&format!(
                "SELECT {METRIC_COLUMNS} FROM consensus_ui_heartbeats \
                     WHERE height % ?2 = 0 \
                     OR height = (SELECT MAX(height) FROM consensus_ui_heartbeats) \
                     ORDER BY height DESC LIMIT ?1"
            ))?;
            statement
                .query_map(params![limit, step], decode_metric)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .context("decoding metric rows")
        })
    }

    pub fn clear(&self) -> Result<()> {
        self.with_connection_mut(|connection| {
            let transaction = connection.transaction().context("starting UI clear")?;
            transaction.execute("DELETE FROM consensus_ui_heartbeats", [])?;
            transaction.execute("DELETE FROM consensus_ui_block_details", [])?;
            transaction.execute("DELETE FROM consensus_ui_tickets", [])?;
            transaction.execute("DELETE FROM consensus_ui_status", [])?;
            transaction.commit().context("committing UI clear")
        })
    }

    fn with_connection<T>(&self, operation: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let connection = Connection::open(&self.path)
            .with_context(|| format!("opening UI database {}", self.path.display()))?;
        operation(&connection)
    }

    fn with_connection_mut<T>(
        &self,
        operation: impl FnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        let mut connection = Connection::open(&self.path)
            .with_context(|| format!("opening UI database {}", self.path.display()))?;
        operation(&mut connection)
    }
}

/// Everything a projection writes. Building it needs chain data; writing it only needs SQLite, so
/// the node stays available during the commit.
pub struct ProjectionBatch {
    common_height: Option<u64>,
    rows: Vec<ProjectionRow>,
    status: UiStatus,
}

struct ProjectionRow {
    detail_json: String,
    tickets: Vec<ProjectedTicket>,
    block_hash: String,
    parent_hash: Option<String>,
    height: u64,
    timestamp: u64,
    miner_public_key: String,
    ledger_miner_public_key: Option<String>,
    heartbeat_reward: u64,
    ledger_reward: u64,
    target: String,
    ticket_count: usize,
    has_ledger_block: bool,
    ledger_transaction_count: usize,
    cumulative_ledger_transactions: u64,
    ticket_budget: u64,
    heartbeat_bytes: u64,
    chain_bytes: u64,
    interval_seconds: Option<u64>,
    minted: u64,
    utxos: usize,
    tracked_tickets: usize,
    ledger_blocks: u64,
    active_tickets: usize,
    ticket_weight: u64,
}

struct ProjectedTicket {
    id: String,
    mining_public_key: String,
    budget: u64,
    /// Zero when the inputs' values are unknown, which only the genesis block could cause.
    fee: u64,
}

fn prepare_projection(transaction: &Transaction<'_>, chain: &Chain) -> Result<ProjectionBatch> {
    let common_height = projection_common_height(transaction, chain)?;
    let (mut chain_bytes, mut cumulative_ledger_transactions, mut previous_timestamp) =
        match common_height {
            Some(height) => transaction
                .query_row(
                    "SELECT chain_bytes, cumulative_ledger_transactions, timestamp \
                 FROM consensus_ui_heartbeats WHERE height = ?1",
                    [height],
                    |row| {
                        Ok((
                            row.get::<_, u64>(0)?,
                            row.get::<_, u64>(1)?,
                            Some(row.get::<_, u64>(2)?),
                        ))
                    },
                )
                .context("reading projection prefix")?,
            None => (0, 0, None),
        };
    let mut rows = Vec::new();
    let mut previous_state = None;
    for block in chain.canonical_blocks_after(common_height) {
        let parent = match (previous_state.take(), block.header.parent) {
            (Some(state), _) => Some(state),
            (None, Some(parent)) => Some(
                chain
                    .state(&parent)
                    .with_context(|| format!("reading state of parent {}", hex(&parent)))?,
            ),
            (None, None) => None,
        };
        let height = block.header.height;
        let state = match &parent {
            Some(parent) => chain.child_state(parent, block),
            None => chain.state(&block.hash()),
        }
        .with_context(|| format!("reading state for Heartbeat {height}"))?;
        let ledger_miner_public_key =
            ledger_winner_public_key(block, parent.as_deref()).map(|key| hex(&key));
        let payouts = parent
            .as_ref()
            .map(|parent| block_payouts(parent, block))
            .transpose()
            .with_context(|| format!("calculating rewards of Heartbeat {height}"))?
            .unwrap_or_default();
        // What the miner key itself receives: a split pays the rest to other addresses.
        let heartbeat_reward = heartbeat_payout_outputs(
            &block.header.miner_public_key,
            &block.header.reward_split,
            payouts
                .heartbeat_total()
                .context("Heartbeat reward overflow")?,
        )
        .context("splitting the Heartbeat reward")?
        .last()
        .filter(|(index, _)| *index as usize == block.header.reward_split.len())
        .map_or(0, |(_, output)| output.value);
        let ledger_reward = payouts
            .subsidy
            .checked_add(payouts.winner_fees)
            .context("Ledger reward overflow")?;
        let ledger_transaction_count = block
            .sidecar
            .as_ref()
            .map_or(0, |sidecar| sidecar.transactions.len());
        cumulative_ledger_transactions = cumulative_ledger_transactions
            .checked_add(
                u64::try_from(ledger_transaction_count)
                    .context("Ledger transaction count overflow")?,
            )
            .context("cumulative Ledger transaction count overflow")?;
        let ticket_budget = block.tickets.iter().try_fold(0_u64, |total, ticket| {
            total
                .checked_add(ticket.budget)
                .context("ticket budget overflow")
        })?;
        let heartbeat_bytes = u64::try_from(
            block.canonical_size()
                + block
                    .sidecar
                    .as_ref()
                    .map_or(0, |sidecar| sidecar.canonical_size()),
        )
        .context("Heartbeat byte size overflow")?;
        chain_bytes = chain_bytes
            .checked_add(heartbeat_bytes)
            .context("chain byte size overflow")?;
        let (active_tickets, ticket_weight) = active_ticket_metrics(&state, height)?;
        let detail = block_detail_view(block, parent.as_deref())
            .with_context(|| format!("building detail of Heartbeat {height}"))?;
        let tickets = detail
            .tickets
            .iter()
            .map(|ticket| ProjectedTicket {
                id: ticket.id.clone(),
                mining_public_key: ticket.mining_public_key.clone(),
                budget: ticket.budget,
                fee: ticket.fee.unwrap_or(0),
            })
            .collect();
        rows.push(ProjectionRow {
            detail_json: serde_json::to_string(&detail).context("serializing block detail")?,
            tickets,
            block_hash: hex(&block.hash()),
            parent_hash: block.header.parent.map(|hash| hex(&hash)),
            height,
            timestamp: block.header.timestamp,
            miner_public_key: hex(&block.header.miner_public_key),
            ledger_miner_public_key,
            heartbeat_reward,
            ledger_reward,
            target: hex(&block.header.target),
            ticket_count: block.tickets.len(),
            has_ledger_block: block.sidecar.is_some(),
            ledger_transaction_count,
            cumulative_ledger_transactions,
            ticket_budget,
            heartbeat_bytes,
            chain_bytes,
            interval_seconds: previous_timestamp
                .map(|timestamp| block.header.timestamp.saturating_sub(timestamp)),
            minted: state.minted,
            utxos: state.utxos.len(),
            tracked_tickets: state.tickets.len(),
            ledger_blocks: state.ledger_blocks,
            active_tickets,
            ticket_weight,
        });
        previous_timestamp = Some(block.header.timestamp);
        previous_state = Some(state);
    }
    let tip = chain.tip();
    Ok(ProjectionBatch {
        common_height,
        rows,
        status: UiStatus {
            height: tip.height,
            tip_hash: hex(&tip.tip),
            ledger_blocks: tip.ledger_blocks,
            minted: tip.minted,
            tracked_tickets: tip.tickets.len(),
            utxos: tip.utxos.len(),
        },
    })
}

fn apply_projection(transaction: &Transaction<'_>, batch: &ProjectionBatch) -> Result<()> {
    if let Some(height) = batch.common_height {
        transaction.execute(
            "DELETE FROM consensus_ui_heartbeats WHERE height > ?1",
            [height],
        )?;
        transaction.execute(
            "DELETE FROM consensus_ui_block_details WHERE height > ?1",
            [height],
        )?;
        transaction.execute(
            "DELETE FROM consensus_ui_tickets WHERE height > ?1",
            [height],
        )?;
    } else {
        transaction.execute("DELETE FROM consensus_ui_heartbeats", [])?;
        transaction.execute("DELETE FROM consensus_ui_block_details", [])?;
        transaction.execute("DELETE FROM consensus_ui_tickets", [])?;
    }
    for row in &batch.rows {
        transaction
            .execute(
                "INSERT OR REPLACE INTO consensus_ui_block_details(height, block_hash, detail_json) \
                 VALUES(?1, ?2, ?3)",
                params![row.height, row.block_hash, row.detail_json],
            )
            .context("persisting block detail")?;
        for ticket in &row.tickets {
            transaction
                .execute(
                    "INSERT OR REPLACE INTO consensus_ui_tickets(height, ticket_id, \
                     mining_public_key, budget, fee) VALUES(?1, ?2, ?3, ?4, ?5)",
                    params![
                        row.height,
                        ticket.id,
                        ticket.mining_public_key,
                        ticket.budget,
                        ticket.fee
                    ],
                )
                .context("persisting ticket purchase")?;
        }
        transaction
            .execute(
                "INSERT INTO consensus_ui_heartbeats(height, block_hash, parent_hash, timestamp, \
                 miner_public_key, target, ticket_count, has_ledger_block, \
                 ledger_transaction_count, cumulative_ledger_transactions, ticket_budget, heartbeat_bytes, chain_bytes, \
                 interval_seconds, minted, utxos, tracked_tickets, ledger_blocks, active_tickets, \
                 ticket_weight, ledger_miner_public_key, heartbeat_reward, ledger_reward) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)",
                params![
                    row.height,
                    row.block_hash,
                    row.parent_hash,
                    row.timestamp,
                    row.miner_public_key,
                    row.target,
                    row.ticket_count,
                    i64::from(row.has_ledger_block),
                    row.ledger_transaction_count,
                    row.cumulative_ledger_transactions,
                    row.ticket_budget,
                    row.heartbeat_bytes,
                    row.chain_bytes,
                    row.interval_seconds,
                    row.minted,
                    row.utxos,
                    row.tracked_tickets,
                    row.ledger_blocks,
                    row.active_tickets,
                    row.ticket_weight,
                    row.ledger_miner_public_key,
                    row.heartbeat_reward,
                    row.ledger_reward,
                ],
            )
            .with_context(|| format!("projecting Heartbeat {}", row.height))?;
    }
    let status = &batch.status;
    transaction.execute(
        "INSERT INTO consensus_ui_status(id, height, tip_hash, ledger_blocks, minted, tracked_tickets, utxos) \
         VALUES(1, ?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(id) DO UPDATE SET \
         height = excluded.height, tip_hash = excluded.tip_hash, \
         ledger_blocks = excluded.ledger_blocks, minted = excluded.minted, \
         tracked_tickets = excluded.tracked_tickets, utxos = excluded.utxos",
        params![
            status.height,
            status.tip_hash,
            status.ledger_blocks,
            status.minted,
            status.tracked_tickets,
            status.utxos,
        ],
    )?;
    Ok(())
}

fn projection_common_height(transaction: &Transaction<'_>, chain: &Chain) -> Result<Option<u64>> {
    let mut statement = transaction
        .prepare(
            "SELECT height, block_hash FROM consensus_ui_heartbeats \
             WHERE height <= ?1 ORDER BY height DESC",
        )
        .context("preparing projection ancestor query")?;
    let rows = statement
        .query_map([chain.tip().height], |row| {
            Ok((row.get::<_, u64>(0)?, row.get::<_, String>(1)?))
        })
        .context("querying projection ancestor")?;
    for row in rows {
        let (height, stored_hash) = row.context("reading projection ancestor")?;
        if chain
            .canonical_block_at_height(height)
            .is_some_and(|block| hex(&block.hash()) == stored_hash)
        {
            return Ok(Some(height));
        }
    }
    Ok(None)
}

/// The columns `decode_heartbeat` reads, in its order.
const HEARTBEAT_SUMMARY_COLUMNS: &str = "height, block_hash, parent_hash, timestamp, \
    miner_public_key, target, ticket_count, has_ledger_block, ledger_transaction_count, \
    ticket_budget, heartbeat_bytes, chain_bytes, interval_seconds, minted, utxos, \
    tracked_tickets, ledger_blocks, active_tickets, ticket_weight, ledger_miner_public_key";

/// The columns `decode_metric` reads, in its order.
const METRIC_COLUMNS: &str = "height, timestamp, target, has_ledger_block, \
    ledger_transaction_count, cumulative_ledger_transactions, heartbeat_bytes, chain_bytes, interval_seconds, minted, utxos, \
    ledger_blocks, active_tickets, ticket_weight";

/// The newest Heartbeats, optionally below a height: `?1` is the limit and `?2` the height.
fn heartbeats_before_query(below_height: bool) -> String {
    let filter = if below_height {
        "WHERE height < ?2 "
    } else {
        ""
    };
    format!(
        "SELECT {HEARTBEAT_SUMMARY_COLUMNS} FROM consensus_ui_heartbeats \
         {filter}ORDER BY height DESC LIMIT ?1"
    )
}

fn decode_heartbeat(row: &rusqlite::Row<'_>) -> rusqlite::Result<UiHeartbeat> {
    let miner_public_key: String = row.get(4)?;
    let ledger_miner_public_key: Option<String> = row.get(19)?;
    Ok(UiHeartbeat {
        height: row.get(0)?,
        block_hash: row.get(1)?,
        parent_hash: row.get(2)?,
        timestamp: row.get(3)?,
        miner_address: address_hex(&miner_public_key),
        miner_public_key,
        ledger_miner_address: ledger_miner_public_key.as_deref().and_then(address_hex),
        ledger_miner_public_key,
        target: row.get(5)?,
        ticket_count: row.get(6)?,
        has_ledger_block: row.get::<_, i64>(7)? != 0,
        ledger_transaction_count: row.get(8)?,
        ticket_budget: row.get(9)?,
        heartbeat_bytes: row.get(10)?,
        chain_bytes: row.get(11)?,
        interval_seconds: row.get(12)?,
        minted: row.get(13)?,
        utxos: row.get(14)?,
        tracked_tickets: row.get(15)?,
        ledger_blocks: row.get(16)?,
        active_tickets: row.get(17)?,
        ticket_weight: row.get(18)?,
    })
}

fn decode_metric(row: &rusqlite::Row<'_>) -> rusqlite::Result<UiMetric> {
    Ok(UiMetric {
        height: row.get(0)?,
        timestamp: row.get(1)?,
        target: row.get(2)?,
        has_ledger_block: row.get::<_, i64>(3)? != 0,
        ledger_transaction_count: row.get(4)?,
        cumulative_ledger_transactions: row.get(5)?,
        heartbeat_bytes: row.get(6)?,
        chain_bytes: row.get(7)?,
        interval_seconds: row.get(8)?,
        minted: row.get(9)?,
        utxos: row.get(10)?,
        ledger_blocks: row.get(11)?,
        active_tickets: row.get(12)?,
        ticket_weight: row.get(13)?,
    })
}

/// Contacts and outputs use addresses, while blocks name miners by public key.
fn address_hex(public_key: &str) -> Option<String> {
    decode_hex_32(public_key, "public key")
        .ok()
        .map(|key| hex(&address_from_public_key(&key)))
}

fn active_ticket_metrics(
    state: &crate::consensus::ConsensusState,
    height: u64,
) -> Result<(usize, u64)> {
    let mut count = 0_usize;
    let mut weight = 0_u64;
    for ticket in state.tickets.values() {
        if let Some(ticket_weight) = ticket.weight_at(height) {
            count = count
                .checked_add(1)
                .context("active ticket count overflow")?;
            weight = weight
                .checked_add(ticket_weight)
                .context("active ticket weight overflow")?;
        }
    }
    Ok((count, weight))
}

/// Returns whether any column was added.
fn migrate_schema(connection: &Connection) -> Result<bool> {
    let columns = connection
        .prepare("PRAGMA table_info(consensus_ui_heartbeats)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut added_columns = false;
    for (name, definition) in HEARTBEAT_METRIC_COLUMNS {
        if !columns.iter().any(|column| column == name) {
            connection.execute_batch(&format!(
                "ALTER TABLE consensus_ui_heartbeats ADD COLUMN {name} {definition}"
            ))?;
            added_columns = true;
        }
    }
    Ok(added_columns)
}

/// Rows from before a metric column hold its default, and projection never revisits a row whose
/// block hash still matches, so the rebuildable table starts over. Projected rows always have
/// `chain_bytes > 0`, so a zero repairs databases migrated before this check existed. That query
/// scans the table, so this runs once per open.
fn discard_stale_rows(connection: &Connection, added_columns: bool) -> Result<()> {
    let stale = added_columns
        || connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM consensus_ui_heartbeats WHERE chain_bytes = 0) \
             OR (EXISTS(SELECT 1 FROM consensus_ui_heartbeats) \
                 AND NOT EXISTS(SELECT 1 FROM consensus_ui_block_details))",
            [],
            |row| row.get::<_, bool>(0),
        )?;
    if stale {
        connection.execute("DELETE FROM consensus_ui_heartbeats", [])?;
        connection.execute("DELETE FROM consensus_ui_tickets", [])?;
    }
    Ok(())
}

fn hex(bytes: &Hash) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(DIGITS[(byte >> 4) as usize] as char);
        output.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consensus::{
        HEARTBEAT_TARGET_INTERVAL_SECS, TrackedTicket, chain_params, mine_child, pinned_genesis,
    };

    #[test]
    fn ticket_metrics_follow_active_slots_and_spread_budget_exactly() {
        let (_, mut state) = pinned_genesis().unwrap();
        state.tickets.insert(
            [8; 32],
            TrackedTicket {
                id: [8; 32],
                included_height: 10,
                budget: 10,
                duration: 3,
                mining_public_key: [9; 32],
                lottery_seed: [10; 32],
            },
        );

        assert_eq!(active_ticket_metrics(&state, 15).unwrap(), (0, 0));
        assert_eq!(active_ticket_metrics(&state, 16).unwrap(), (1, 4));
        assert_eq!(active_ticket_metrics(&state, 17).unwrap(), (1, 3));
        assert_eq!(active_ticket_metrics(&state, 18).unwrap(), (1, 3));
        assert_eq!(active_ticket_metrics(&state, 19).unwrap(), (0, 0));
    }

    #[test]
    fn a_previously_migrated_projection_with_zero_metrics_is_rebuilt() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ui.sqlite3");
        let store = ConsensusUiStore::open(&path).unwrap();
        store.project(&Chain::from_genesis().unwrap()).unwrap();
        drop(store);
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE consensus_ui_heartbeats SET chain_bytes = 0", [])
            .unwrap();
        // The check scans the table, so ordinary reads must not run it.
        assert_eq!(
            ConsensusUiStore { path: path.clone() }
                .metrics(None)
                .unwrap()
                .len(),
            1
        );

        let store = ConsensusUiStore::open(&path).unwrap();
        assert!(store.metrics(None).unwrap().is_empty());
        store.project(&Chain::from_genesis().unwrap()).unwrap();
        assert!(store.metrics(None).unwrap()[0].chain_bytes > 0);
    }

    #[test]
    fn wallet_rewards_come_from_the_projection_within_the_window() {
        let directory = tempfile::tempdir().unwrap();
        let store = ConsensusUiStore::open(directory.path().join("ui.sqlite3")).unwrap();
        let mut chain = Chain::from_genesis().unwrap();
        for (height, miner) in [(1, 92), (2, 93), (3, 92)] {
            let timestamp =
                chain_params().genesis_timestamp + height * HEARTBEAT_TARGET_INTERVAL_SECS;
            let block = mine_child(chain.tip(), timestamp, [miner; 32], Vec::new(), None)
                .unwrap()
                .0;
            assert!(chain.submit(block, timestamp).unwrap());
        }
        store.project(&chain).unwrap();
        let blocks = chain.canonical_blocks();
        let miner = hex(&[92; 32]);

        let rewards = store.wallet_rewards(&miner, 10).unwrap();
        assert_eq!(rewards.len(), 2);
        assert!(rewards.contains_key(&hex(&blocks[1].hash())));
        assert!(rewards.contains_key(&hex(&blocks[3].hash())));
        assert!(rewards.values().all(|reward| reward.ledger == 0));

        let newest = store.wallet_rewards(&miner, 1).unwrap();
        assert_eq!(newest.len(), 1);
        assert!(newest.contains_key(&hex(&blocks[3].hash())));

        let older = store.wallet_rewards_before(&miner, Some(3), 2).unwrap();
        assert_eq!(older.len(), 1);
        assert!(older.contains_key(&hex(&blocks[1].hash())));
    }

    #[test]
    fn mining_summary_counts_one_key_within_the_window() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ui.sqlite3");
        let store = ConsensusUiStore::open(&path).unwrap();
        assert_eq!(
            store.mining_summary(&hex(&[92; 32]), None).unwrap(),
            UiMiningSummary::default()
        );
        let mut chain = Chain::from_genesis().unwrap();
        for (height, miner) in [(1, 92), (2, 93), (3, 92)] {
            let timestamp =
                chain_params().genesis_timestamp + height * HEARTBEAT_TARGET_INTERVAL_SECS;
            let block = mine_child(chain.tip(), timestamp, [miner; 32], Vec::new(), None)
                .unwrap()
                .0;
            assert!(chain.submit(block, timestamp).unwrap());
        }
        store.project(&chain).unwrap();
        let miner = hex(&[92; 32]);
        // Without tickets or transactions a Heartbeat pays nothing, and ticket purchases need a
        // funded key, so the rows get their amounts here: the summary only reads the projection.
        Connection::open(&path)
            .unwrap()
            .execute_batch(&format!(
                "UPDATE consensus_ui_heartbeats SET heartbeat_reward = height * 10;
                 INSERT INTO consensus_ui_tickets VALUES (1, 'a', '{miner}', 500, 2);
                 INSERT INTO consensus_ui_tickets VALUES (3, 'b', '{miner}', 700, 3);
                 INSERT INTO consensus_ui_tickets VALUES (3, 'c', 'other', 900, 4);"
            ))
            .unwrap();

        let all = store.mining_summary(&miner, None).unwrap();
        assert_eq!((all.from_height, all.to_height), (Some(1), Some(3)));
        assert_eq!((all.heartbeats, all.heartbeat_blocks), (3, 2));
        assert_eq!(all.heartbeat_rewards, 40);
        assert_eq!((all.ledger_wins, all.ledger_rewards), (0, 0));
        assert_eq!(
            (all.tickets, all.ticket_budget, all.ticket_fees),
            (2, 1_200, 5)
        );

        let newest = store.mining_summary(&miner, Some(1)).unwrap();
        assert_eq!((newest.from_height, newest.heartbeats), (Some(3), 1));
        assert_eq!(newest.heartbeat_blocks, 1);
        assert_eq!(newest.heartbeat_rewards, 30);
        assert_eq!((newest.tickets, newest.ticket_budget), (1, 700));
    }

    #[test]
    fn a_projection_from_before_the_ticket_table_is_rebuilt() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ui.sqlite3");
        let store = ConsensusUiStore::open(&path).unwrap();
        store.project(&Chain::from_genesis().unwrap()).unwrap();
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "DROP INDEX consensus_ui_tickets_by_key; DROP TABLE consensus_ui_tickets;",
            )
            .unwrap();

        let reopened = ConsensusUiStore::open(&path).unwrap();
        assert!(reopened.heartbeats_before(None, 10).unwrap().is_empty());
        reopened.project(&Chain::from_genesis().unwrap()).unwrap();
        assert_eq!(reopened.heartbeats_before(None, 10).unwrap().len(), 1);
    }

    #[test]
    fn leaderboards_rank_miners_within_the_window_without_genesis() {
        let directory = tempfile::tempdir().unwrap();
        let store = ConsensusUiStore::open(directory.path().join("ui.sqlite3")).unwrap();
        let mut chain = Chain::from_genesis().unwrap();
        store.project(&chain).unwrap();
        assert_eq!(
            store.leaderboards(None, 10).unwrap(),
            UiLeaderboards::default()
        );

        for (height, miner) in [(1, 81), (2, 82), (3, 81), (4, 83)] {
            let timestamp =
                chain_params().genesis_timestamp + height * HEARTBEAT_TARGET_INTERVAL_SECS;
            let block = mine_child(chain.tip(), timestamp, [miner; 32], Vec::new(), None)
                .unwrap()
                .0;
            assert!(chain.submit(block, timestamp).unwrap());
        }
        store.project(&chain).unwrap();
        let address = |miner: u8| hex(&address_from_public_key(&[miner; 32]));
        let addresses = |ranks: &[UiMinerRank]| {
            ranks
                .iter()
                .map(|rank| (rank.address.clone(), rank.blocks))
                .collect::<Vec<_>>()
        };

        let all = store.leaderboards(None, 10).unwrap();
        assert_eq!((all.from_height, all.to_height), (Some(1), Some(4)));
        assert_eq!((all.heartbeats, all.heartbeat_miner_count), (4, 3));
        assert_eq!((all.ledger_blocks, all.ledger_winner_count), (0, 0));
        assert!(all.ledger_winners.is_empty());
        // Ties in blocks fall back to rewards and then key order, so only the leader is fixed.
        assert_eq!(addresses(&all.heartbeat_miners)[0], (address(81), 2));
        assert_eq!(all.heartbeat_miners.len(), 3);

        let limited = store.leaderboards(None, 1).unwrap();
        assert_eq!(limited.heartbeat_miners.len(), 1);
        assert_eq!(limited.heartbeat_miner_count, 3);

        let newest = store.leaderboards(Some(2), 10).unwrap();
        assert_eq!((newest.from_height, newest.heartbeats), (Some(3), 2));
        let mut ranked = addresses(&newest.heartbeat_miners);
        ranked.sort();
        let mut expected = vec![(address(81), 1), (address(83), 1)];
        expected.sort();
        assert_eq!(ranked, expected);
    }

    #[test]
    fn unlimited_metrics_are_thinned_and_keep_the_newest_heartbeat() {
        let directory = tempfile::tempdir().unwrap();
        let store = ConsensusUiStore::open(directory.path().join("ui.sqlite3")).unwrap();
        let mut chain = Chain::from_genesis().unwrap();
        for height in 1..=4 {
            let timestamp =
                chain_params().genesis_timestamp + height * HEARTBEAT_TARGET_INTERVAL_SECS;
            let block = mine_child(chain.tip(), timestamp, [91; 32], Vec::new(), None)
                .unwrap()
                .0;
            assert!(chain.submit(block, timestamp).unwrap());
        }
        store.project(&chain).unwrap();
        let heights = |rows: Vec<UiMetric>| rows.iter().map(|row| row.height).collect::<Vec<_>>();

        assert_eq!(
            heights(store.metric_rows(None, 5).unwrap()),
            [4, 3, 2, 1, 0]
        );
        assert_eq!(heights(store.metric_rows(None, 2).unwrap()), [4, 3, 0]);
        assert_eq!(heights(store.metric_rows(Some(2), 2).unwrap()), [4, 3]);
    }

    #[test]
    fn projection_replaces_a_reorged_suffix_and_preserves_other_tables() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ui.sqlite3");
        let store = ConsensusUiStore::open(&path).unwrap();
        let mut chain = Chain::from_genesis().unwrap();
        let genesis = chain.tip().clone();
        let timestamp = chain_params().genesis_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        let (left, _) = mine_child(&genesis, timestamp, [71; 32], Vec::new(), None).unwrap();
        let (right, right_state) =
            mine_child(&genesis, timestamp, [72; 32], Vec::new(), None).unwrap();
        assert!(chain.submit(left.clone(), timestamp).unwrap());
        store.project(&chain).unwrap();

        assert!(!chain.submit(right.clone(), timestamp).unwrap());
        let (right_child, _) = mine_child(
            &right_state,
            timestamp + HEARTBEAT_TARGET_INTERVAL_SECS,
            [73; 32],
            Vec::new(),
            None,
        )
        .unwrap();
        assert!(
            chain
                .submit(right_child, timestamp + HEARTBEAT_TARGET_INTERVAL_SECS)
                .unwrap()
        );
        Connection::open(&path)
            .unwrap()
            .execute("CREATE TABLE unrelated(value INTEGER)", [])
            .unwrap();
        store.project(&chain).unwrap();

        let rows = store.heartbeats_before(None, 10).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].block_hash, hex(&right.hash()));
        let older = store.heartbeats_before(Some(2), 10).unwrap();
        assert_eq!(
            older.iter().map(|row| row.height).collect::<Vec<_>>(),
            [1, 0]
        );
        let metrics = store.metrics(Some(2)).unwrap();
        assert_eq!(
            metrics.iter().map(|row| row.height).collect::<Vec<_>>(),
            [2, 1]
        );
        assert!(metrics[0].chain_bytes > metrics[1].chain_bytes);
        assert_eq!(
            metrics[0].interval_seconds,
            Some(HEARTBEAT_TARGET_INTERVAL_SECS)
        );
        assert!(metrics[0].heartbeat_bytes > 0);
        assert_eq!(metrics[0].minted, chain.tip().minted);
        assert_eq!(metrics[0].utxos, chain.tip().utxos.len());
        assert_eq!(store.status().unwrap().unwrap().height, 2);
        assert!(
            Connection::open(&path)
                .unwrap()
                .prepare("SELECT * FROM unrelated")
                .is_ok()
        );
    }

    #[test]
    fn projection_appends_without_rewriting_the_metric_prefix() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ui.sqlite3");
        let store = ConsensusUiStore::open(&path).unwrap();
        let mut chain = Chain::from_genesis().unwrap();
        let first_timestamp = chain_params().genesis_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        let first = mine_child(chain.tip(), first_timestamp, [81; 32], Vec::new(), None)
            .unwrap()
            .0;
        assert!(chain.submit(first, first_timestamp).unwrap());
        store.project(&chain).unwrap();
        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE consensus_ui_heartbeats SET cumulative_ledger_transactions = 7 \
                 WHERE height = 1",
                [],
            )
            .unwrap();
        connection
            .execute_batch(
                r#"
CREATE TRIGGER protect_metric_prefix_update
BEFORE UPDATE ON consensus_ui_heartbeats WHEN OLD.height <= 1
BEGIN SELECT RAISE(FAIL, 'metric prefix was rewritten'); END;
CREATE TRIGGER protect_metric_prefix_delete
BEFORE DELETE ON consensus_ui_heartbeats WHEN OLD.height <= 1
BEGIN SELECT RAISE(FAIL, 'metric prefix was deleted'); END;
"#,
            )
            .unwrap();

        let second_timestamp = first_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        let second = mine_child(chain.tip(), second_timestamp, [82; 32], Vec::new(), None)
            .unwrap()
            .0;
        assert!(chain.submit(second, second_timestamp).unwrap());
        store.project(&chain).unwrap();

        assert_eq!(store.status().unwrap().unwrap().height, 2);
        assert_eq!(store.metrics(None).unwrap().len(), 3);
        assert_eq!(
            store.metrics(Some(1)).unwrap()[0].cumulative_ledger_transactions,
            7
        );
    }

    #[test]
    fn opening_an_old_projection_adds_metric_columns() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ui.sqlite3");
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE consensus_ui_heartbeats (
                    height INTEGER PRIMARY KEY,
                    block_hash TEXT NOT NULL UNIQUE,
                    parent_hash TEXT,
                    timestamp INTEGER NOT NULL,
                    miner_public_key TEXT NOT NULL,
                    target TEXT NOT NULL,
                    ticket_count INTEGER NOT NULL,
                    has_ledger_block INTEGER NOT NULL,
                    ledger_transaction_count INTEGER NOT NULL
                );
                INSERT INTO consensus_ui_heartbeats VALUES (0, 'old', NULL, 1, 'miner', 'ff', 0, 0, 0);",
            )
            .unwrap();

        let store = ConsensusUiStore::open(&path).unwrap();
        assert!(store.metrics(None).unwrap().is_empty());
        store.project(&Chain::from_genesis().unwrap()).unwrap();
        assert!(store.metrics(None).unwrap()[0].chain_bytes > 0);
        let connection = Connection::open(&path).unwrap();
        let mut statement = connection
            .prepare("PRAGMA table_info(consensus_ui_heartbeats)")
            .unwrap();
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        for (column, _) in HEARTBEAT_METRIC_COLUMNS {
            assert!(columns.iter().any(|existing| existing == column));
        }
    }

    #[test]
    fn rows_from_before_block_details_are_projected_again() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ui.sqlite3");
        let store = ConsensusUiStore::open(&path).unwrap();
        store.project(&Chain::from_genesis().unwrap()).unwrap();
        Connection::open(&path)
            .unwrap()
            .execute("DELETE FROM consensus_ui_block_details", [])
            .unwrap();

        let reopened = ConsensusUiStore::open(&path).unwrap();
        assert!(reopened.heartbeats_before(None, 10).unwrap().is_empty());
    }

    #[test]
    fn clear_removes_only_consensus_projection_rows() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ui.sqlite3");
        let store = ConsensusUiStore::open(&path).unwrap();
        store.project(&Chain::from_genesis().unwrap()).unwrap();
        Connection::open(&path)
            .unwrap()
            .execute("CREATE TABLE unrelated(value INTEGER)", [])
            .unwrap();

        store.clear().unwrap();

        assert!(store.status().unwrap().is_none());
        assert!(store.heartbeats_before(None, 10).unwrap().is_empty());
        assert!(
            Connection::open(&path)
                .unwrap()
                .prepare("SELECT * FROM unrelated")
                .is_ok()
        );
    }

    #[test]
    fn heartbeat_pages_seek_by_height_instead_of_scanning() {
        let directory = tempfile::tempdir().unwrap();
        let store = ConsensusUiStore::open(directory.path().join("ui.sqlite3")).unwrap();
        store
            .with_connection(|connection| {
                for below_height in [false, true] {
                    let mut statement = connection.prepare(&format!(
                        "EXPLAIN QUERY PLAN {}",
                        heartbeats_before_query(below_height)
                    ))?;
                    let detail = |row: &rusqlite::Row<'_>| row.get::<_, String>(3);
                    let plan: Vec<String> = if below_height {
                        statement
                            .query_map(params![1, 1], detail)?
                            .collect::<rusqlite::Result<_>>()?
                    } else {
                        statement
                            .query_map(params![1], detail)?
                            .collect::<rusqlite::Result<_>>()?
                    };
                    let plan = plan.join(" | ");
                    assert!(
                        !plan.contains("USE TEMP B-TREE"),
                        "pages are read in key order: {plan}"
                    );
                    if below_height {
                        assert!(
                            plan.contains("USING INTEGER PRIMARY KEY"),
                            "a page below a height seeks on the key: {plan}"
                        );
                    }
                }
                Ok(())
            })
            .unwrap();
    }
}
