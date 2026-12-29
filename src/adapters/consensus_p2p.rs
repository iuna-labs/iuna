//! Bounded P2P wire objects.
//!
//! Transport sessions can reuse the existing TCP supervision, peer book and line framing while
//! speaking this separate network contract. Winner-signed Ledger candidates are relayed as
//! standalone objects; the unsigned deadline fallback is built deterministically by miners.

use std::collections::BTreeSet;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::consensus::{
    CandidateHeader, Hash, HeartbeatBlock, HeartbeatHeader, MAX_HEARTBEAT_BLOCK_BYTES,
    PROTOCOL_VERSION, Sidecar, TicketTransaction, Transaction, chain_params, merkle_root,
    tagged_hash,
};

pub const MAX_WIRE_LINE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_BLOCKS_PER_MESSAGE: usize = 8;
pub const MAX_LOCATOR_HASHES: usize = 32;
pub const MAX_INVENTORY_HASHES: usize = 256;
pub const MAX_RELAY_TRANSACTIONS: usize = 1_024;
pub const MAX_RELAY_TICKETS: usize = 256;
pub const MAX_RELAY_CANDIDATES: usize = 8;
pub const MAX_SHORT_IDS: usize = 32_768;
/// Public peer endpoints carried in Hello. Keeping this small bounds unsolicited discovery dials.
pub const MAX_HELLO_PEERS: usize = 8;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Hello {
    pub protocol_version: u16,
    pub network_id: String,
    pub genesis_hash: Hash,
    pub height: u64,
    pub tip_hash: Hash,
    /// Public P2P endpoint, when this node opted into accepting inbound peers. Optional keeps the
    /// handshake compatible with nodes from before public-node settings returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen_addr: Option<String>,
    /// Reachable peers this node currently has an outbound session with. This optional field is
    /// ignored by older nodes, so peer discovery can return without a protocol flag day.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub known_peers: Vec<String>,
    /// Random per session, so a node that dialled itself recognizes its own Hello whatever
    /// address it advertises, without giving peers an identifier that follows it across
    /// addresses. Optional and ignored by older nodes, like the fields above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_nonce: Option<u64>,
}

impl Hello {
    pub fn new(height: u64, tip_hash: Hash) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            network_id: chain_params().id.to_owned(),
            genesis_hash: chain_params().genesis_hash,
            height,
            tip_hash,
            listen_addr: None,
            known_peers: Vec::new(),
            node_nonce: None,
        }
    }

    pub fn with_listen_addr(mut self, listen_addr: Option<String>) -> Self {
        self.listen_addr = listen_addr;
        self
    }

    pub fn with_known_peers(mut self, known_peers: Vec<String>) -> Self {
        self.known_peers = known_peers;
        self
    }

    pub fn with_node_nonce(mut self, node_nonce: u64) -> Self {
        self.node_nonce = Some(node_nonce);
        self
    }

    pub fn validate(&self) -> Result<()> {
        if self.protocol_version != PROTOCOL_VERSION
            || self.network_id != chain_params().id
            || self.genesis_hash != chain_params().genesis_hash
        {
            bail!(
                "peer does not speak the pinned {} protocol",
                chain_params().id
            );
        }
        if self.known_peers.len() > MAX_HELLO_PEERS
            || self.known_peers.iter().any(|address| address.len() > 128)
        {
            bail!("hello peer list exceeds limits");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CompactBlock {
    pub header: HeartbeatHeader,
    pub tickets: Vec<TicketTransaction>,
    pub sidecar_header: Option<CandidateHeader>,
    pub transaction_short_ids: Vec<u64>,
}

impl CompactBlock {
    pub fn from_block(block: &HeartbeatBlock) -> Self {
        let transaction_short_ids = block
            .sidecar
            .as_ref()
            .map(|sidecar| {
                sidecar
                    .transactions
                    .iter()
                    .map(|transaction| short_transaction_id(block.hash(), transaction.id()))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            header: block.header.clone(),
            tickets: block.tickets.clone(),
            sidecar_header: block.sidecar.as_ref().map(|sidecar| sidecar.header.clone()),
            transaction_short_ids,
        }
    }

    pub fn validate_shape(&self) -> Result<()> {
        if self.transaction_short_ids.len() > MAX_SHORT_IDS {
            bail!("compact block contains too many transaction short IDs");
        }
        // A block holds each transaction once. A repeated ID would make rebuilding it copy the same
        // transaction every time, and the header does not commit to this list.
        let unique = self.transaction_short_ids.iter().collect::<BTreeSet<_>>();
        if unique.len() != self.transaction_short_ids.len() {
            bail!("compact block repeats a transaction short ID");
        }
        if self.header.candidate_hash != self.sidecar_header.as_ref().map(CandidateHeader::hash) {
            bail!("compact block candidate commitment does not match its sidecar header");
        }
        if self.sidecar_header.is_none() && !self.transaction_short_ids.is_empty() {
            bail!("compact block without a sidecar contains transaction IDs");
        }
        // The header's work does not cover the tickets, so a peer could pad them up to the line
        // limit and have the node keep that while it waits for missing transactions. Check them
        // against the block size and the header's commitment before anything is kept.
        if self.header.network != chain_params().id {
            bail!("compact block belongs to another network");
        }
        let ticket_bytes = self.tickets.iter().try_fold(0usize, |total, ticket| {
            let total = total + std::mem::size_of::<u32>() + ticket.canonical_size();
            (total <= MAX_HEARTBEAT_BLOCK_BYTES).then_some(total)
        });
        if ticket_bytes.is_none() {
            bail!("compact block tickets exceed the Heartbeat block size");
        }
        let ticket_ids = self
            .tickets
            .iter()
            .map(TicketTransaction::id)
            .collect::<Vec<_>>();
        if self.header.tickets_root != merkle_root(&ticket_ids) {
            bail!("compact block tickets do not match the header's ticket root");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum Envelope {
    Hello(Hello),
    Inventory {
        block_hashes: Vec<Hash>,
    },
    GetBlocks {
        locator: Vec<Hash>,
        limit: u16,
    },
    Blocks {
        blocks: Vec<HeartbeatBlock>,
    },
    CompactBlock(Box<CompactBlock>),
    GetTransactions {
        block_hash: Hash,
        short_ids: Vec<u64>,
    },
    Transactions {
        transactions: Vec<Transaction>,
    },
    Tickets {
        tickets: Vec<TicketTransaction>,
    },
    Candidates {
        candidates: Vec<Sidecar>,
    },
}

impl Envelope {
    pub fn validate_shape(&self) -> Result<()> {
        match self {
            Self::Hello(hello) => hello.validate(),
            Self::Inventory { block_hashes } if block_hashes.len() > MAX_INVENTORY_HASHES => {
                bail!("inventory exceeds hash limit")
            }
            Self::GetBlocks { locator, limit }
                if locator.is_empty()
                    || locator.len() > MAX_LOCATOR_HASHES
                    || usize::from(*limit) > MAX_BLOCKS_PER_MESSAGE
                    || *limit == 0 =>
            {
                bail!("block request exceeds range limits")
            }
            Self::Blocks { blocks } if blocks.len() > MAX_BLOCKS_PER_MESSAGE => {
                bail!("block response exceeds item limit")
            }
            Self::CompactBlock(block) => block.validate_shape(),
            Self::GetTransactions { short_ids, .. } if short_ids.len() > MAX_SHORT_IDS => {
                bail!("missing-transaction request exceeds item limit")
            }
            Self::Transactions { transactions } if transactions.len() > MAX_RELAY_TRANSACTIONS => {
                bail!("transaction relay exceeds item limit")
            }
            Self::Tickets { tickets } if tickets.len() > MAX_RELAY_TICKETS => {
                bail!("ticket relay exceeds item limit")
            }
            Self::Candidates { candidates }
                if candidates.len() > MAX_RELAY_CANDIDATES
                    || candidates.iter().any(|candidate| {
                        candidate.canonical_size() > crate::consensus::MAX_LEDGER_SIDECAR_BYTES
                    }) =>
            {
                bail!("signed candidate relay exceeds limits")
            }
            _ => Ok(()),
        }
    }
}

pub fn encode_line(envelope: &Envelope) -> Result<Vec<u8>> {
    envelope.validate_shape()?;
    let mut bytes = serde_json::to_vec(envelope).context("encoding P2P envelope")?;
    bytes.push(b'\n');
    if bytes.len() > MAX_WIRE_LINE_BYTES {
        bail!("P2P envelope exceeds wire byte limit");
    }
    Ok(bytes)
}

pub fn decode_line(line: &[u8]) -> Result<Envelope> {
    if line.is_empty() || line.len() > MAX_WIRE_LINE_BYTES {
        bail!("P2P line is empty or oversized");
    }
    let payload = line.strip_suffix(b"\n").unwrap_or(line);
    let envelope = serde_json::from_slice::<Envelope>(payload).context("decoding P2P envelope")?;
    envelope.validate_shape()?;
    Ok(envelope)
}

pub fn short_transaction_id(block_hash: Hash, transaction_id: Hash) -> u64 {
    let mut preimage = [0u8; 64];
    preimage[..32].copy_from_slice(&block_hash);
    preimage[32..].copy_from_slice(&transaction_id);
    let hash = tagged_hash(b"IUNA-COMPACT-TXID-v1", &preimage);
    let mut prefix = [0u8; 8];
    prefix.copy_from_slice(&hash[..8]);
    u64::from_be_bytes(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consensus::{Chain, HEARTBEAT_TARGET_INTERVAL_SECS, chain_params, mine_child};

    #[test]
    fn hello_is_bound_to_network_and_genesis() {
        let hello = Hello::new(0, chain_params().genesis_hash);
        assert!(hello.validate().is_ok());
        let mut foreign = hello;
        foreign.genesis_hash = [0; 32];
        assert!(foreign.validate().is_err());
    }

    #[test]
    fn hello_public_endpoint_is_optional_and_backward_compatible() {
        let tip = [9_u8; 32];
        let old = serde_json::json!({
            "protocol_version": PROTOCOL_VERSION,
            "network_id": chain_params().id,
            "genesis_hash": chain_params().genesis_hash,
            "height": 7,
            "tip_hash": tip,
        });
        let decoded: Hello = serde_json::from_value(old).unwrap();
        assert_eq!(decoded.listen_addr, None);
        assert!(decoded.known_peers.is_empty());
        assert_eq!(decoded.node_nonce, None);
        assert!(
            serde_json::to_value(Hello::new(7, tip))
                .unwrap()
                .get("node_nonce")
                .is_none()
        );

        let announced = Hello::new(7, tip)
            .with_listen_addr(Some("203.0.113.10:9444".to_owned()))
            .with_known_peers(vec!["87.215.225.115:9444".to_owned()]);
        assert_eq!(
            serde_json::to_value(&announced).unwrap()["listen_addr"],
            "203.0.113.10:9444"
        );
        assert_eq!(
            serde_json::to_value(announced).unwrap()["known_peers"][0],
            "87.215.225.115:9444"
        );

        let oversized = Hello::new(7, tip)
            .with_known_peers(vec!["8.8.8.8:9444".to_owned(); MAX_HELLO_PEERS + 1]);
        assert!(oversized.validate().is_err());
    }

    #[test]
    fn compact_block_commits_header_without_relaying_candidate_body() {
        let chain = Chain::from_genesis().unwrap();
        let (block, _) = mine_child(
            chain.tip(),
            chain_params().genesis_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS,
            [41; 32],
            Vec::new(),
            None,
        )
        .unwrap();
        let compact = CompactBlock::from_block(&block);
        assert_eq!(compact.header, block.header);
        assert!(compact.sidecar_header.is_none());
        assert!(compact.transaction_short_ids.is_empty());
        assert!(compact.validate_shape().is_ok());
    }

    #[test]
    fn compact_block_tickets_must_fit_a_block_and_match_the_header() {
        let chain = Chain::from_genesis().unwrap();
        let (block, _) = mine_child(
            chain.tip(),
            chain_params().genesis_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS,
            [41; 32],
            Vec::new(),
            None,
        )
        .unwrap();
        let ticket = TicketTransaction {
            version: PROTOCOL_VERSION,
            inputs: vec![crate::consensus::TicketInput {
                previous_output: crate::consensus::OutPoint {
                    transaction_id: [1; 32],
                    output_index: 0,
                },
                public_key: [2; 32],
                signature: vec![3; 64],
            }],
            budget: 1,
            duration: 1,
            mining_public_key: [4; 32],
            lottery_seed: [5; 32],
            change: None,
        };

        let mut uncommitted = CompactBlock::from_block(&block);
        uncommitted.tickets.push(ticket.clone());
        assert!(uncommitted.validate_shape().is_err());

        // Padding past the block size is refused even if the header committed to it.
        let mut padded = CompactBlock::from_block(&block);
        padded.tickets = vec![ticket; MAX_HEARTBEAT_BLOCK_BYTES / 100];
        padded.header.tickets_root = merkle_root(
            &padded
                .tickets
                .iter()
                .map(TicketTransaction::id)
                .collect::<Vec<_>>(),
        );
        let error = padded.validate_shape().unwrap_err();
        assert!(error.to_string().contains("exceed"), "{error:#}");

        let mut foreign = CompactBlock::from_block(&block);
        foreign.header.network = "x".repeat(1_000_000);
        assert!(foreign.validate_shape().is_err());
    }

    #[test]
    fn line_roundtrip_and_item_limits_are_enforced() {
        let envelope = Envelope::Hello(Hello::new(7, [9; 32]));
        assert_eq!(
            decode_line(&encode_line(&envelope).unwrap()).unwrap(),
            envelope
        );
        let oversized = Envelope::Inventory {
            block_hashes: vec![[1; 32]; MAX_INVENTORY_HASHES + 1],
        };
        assert!(encode_line(&oversized).is_err());
        assert!(decode_line(b"{}").is_err());
    }

    #[test]
    fn compact_short_ids_are_block_scoped_and_stable() {
        let transaction = [3; 32];
        assert_eq!(
            short_transaction_id([1; 32], transaction),
            short_transaction_id([1; 32], transaction)
        );
        assert_ne!(
            short_transaction_id([1; 32], transaction),
            short_transaction_id([2; 32], transaction)
        );
    }

    #[test]
    fn a_repeated_transaction_short_id_is_refused() {
        let chain = Chain::from_genesis().unwrap();
        let candidate = CandidateHeader {
            version: PROTOCOL_VERSION,
            lottery_heartbeat: [1; 32],
            lottery_height: 0,
            parent_anchor: [2; 32],
            ticket_id: [3; 32],
            slot: 0,
            lottery_output: [4; 32],
            transactions_root: merkle_root(&[]),
            signature: Vec::new(),
        };
        let (block, _) = mine_child(
            chain.tip(),
            chain_params().genesis_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS,
            [41; 32],
            Vec::new(),
            None,
        )
        .unwrap();
        let mut compact = CompactBlock::from_block(&block);
        compact.header.candidate_hash = Some(candidate.hash());
        compact.sidecar_header = Some(candidate);
        compact.transaction_short_ids = vec![7, 8];
        assert!(compact.validate_shape().is_ok());

        compact.transaction_short_ids = vec![7, 8, 7];
        assert_eq!(
            compact.validate_shape().unwrap_err().to_string(),
            "compact block repeats a transaction short ID"
        );
    }
}
