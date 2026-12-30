//! IUNA consensus.
//!
//! This module is deliberately self contained.  It is the consensus boundary used by the
//! node adapters: no wall clock, persistence, networking, UI or configuration types cross it.
//! All hashes use a length-prefixed canonical binary encoding and explicit domain separation.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use num_bigint::BigUint;
use num_traits::{One, Zero};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub type Amount = u64;
pub type Hash = [u8; 32];
pub type PublicKey = [u8; 32];
/// A domain-separated commitment to the [`Condition`] under which an output may be spent, usually
/// one Ed25519 key. The condition itself is revealed only by the spending input.
pub type Address = [u8; 32];

pub const PROTOCOL_VERSION: u16 = 3;
/// Ledger transactions of this version name a spend [`Condition`] and a [`Witness`] per input
/// instead of only an Ed25519 key. Version [`PROTOCOL_VERSION`] transactions stay valid with their
/// original encoding; Heartbeat headers, tickets and candidates keep [`PROTOCOL_VERSION`].
pub const TRANSACTION_VERSION: u16 = 4;
pub const UNITS_PER_IUNA: Amount = 100_000_000;
pub const MAX_MONEY: Amount = 4_207_680_100_000_000;
pub const GENESIS_REWARD: Amount = UNITS_PER_IUNA;
pub const INITIAL_LEDGER_SUBSIDY: Amount = 50 * UNITS_PER_IUNA;
pub const LEDGER_HALVING_INTERVAL: u64 = 420_768;
pub const HEARTBEAT_TARGET_INTERVAL_SECS: u64 = 60;
/// 60 Heartbeats (one hour): after a tenfold hashrate jump the target is within a factor two in
/// under an hour, while per-block luck still moves it by only about one percent.
pub const ASERT_HALF_LIFE_SECS: i64 = 60 * HEARTBEAT_TARGET_INTERVAL_SECS as i64;
pub const MEDIAN_TIME_WINDOW: usize = 11;
/// Ten Heartbeat intervals of tolerated clock skew; manipulating it shifts one target by at most
/// 2^(600 / half-life), about 12%, which the following solvetime then reverses.
pub const MAX_FUTURE_TIME_SECS: u64 = 10 * 60;
pub const MAX_HEARTBEAT_BLOCK_BYTES: usize = 16 * 1024;
pub const MAX_LEDGER_SIDECAR_BYTES: usize = 512 * 1024;
pub const MAX_TRACKED_TICKETS: usize = 4_096;
pub const MAX_TICKET_DURATION: u64 = 1_440;
pub const LEDGER_TARGET_INTERVAL_HEARTBEATS: u64 = 10;
pub const TICKET_CONFIRMATIONS: u64 = 6;
pub const WINNER_WINDOW: u64 = 3;
pub const MIN_TICKET_BUDGET: Amount = 1_000_000;
pub const LEDGER_GENESIS_ANCHOR: Hash = *b"IUNA-LEDGER-GENESIS-ANCHOR-v1...";
/// RFC 8032 test-vector public key. Its secret is public, so anyone can spend the genesis output.
/// Both networks rely on that to fund their first ticket. Until that ticket is mined, anyone may
/// take the genesis output instead. Mainnet spent it long ago, and testnet coins have no value; a
/// new network whose coins do would need a controlled key to avoid that race.
pub const GENESIS_MINER: PublicKey = [
    0xd7, 0x5a, 0x98, 0x01, 0x82, 0xb1, 0x0a, 0xb7, 0xd5, 0x4b, 0xfe, 0xd3, 0xc9, 0x64, 0x07, 0x3a,
    0x0e, 0xe1, 0x72, 0xf3, 0xda, 0xa6, 0x23, 0x25, 0xaf, 0x02, 0x1a, 0x68, 0xf7, 0x07, 0x51, 0x1a,
];
/// Proof-of-work limit and genesis target, like Bitcoin's `powLimit`/difficulty 1: the target can
/// never be easier, and ASERT raises difficulty from here. 26 leading zero bits (~2^26 hashes) is
/// about one 60-second Heartbeat for a single ~1 MH/s CPU thread; with less hashrate Heartbeats
/// are simply slower. Unit tests use a regtest-like 12-bit limit so they can mine many blocks.
#[cfg(not(any(test, feature = "e2e")))]
pub const MAX_TARGET: Hash = [
    0x00, 0x00, 0x00, 0x3f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
];
#[cfg(any(test, feature = "e2e"))]
pub const MAX_TARGET: Hash = [
    0x00, 0x0f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
];

/// A network a node can run on. A node runs on exactly one, chosen at startup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Network {
    Mainnet,
    Testnet,
}

impl Network {
    pub const ALL: [Self; 2] = [Self::Mainnet, Self::Testnet];

    pub fn params(self) -> &'static ChainParams {
        match self {
            Self::Mainnet => &MAINNET,
            Self::Testnet => &TESTNET,
        }
    }

    /// The short name used on the command line and in saved preferences.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mainnet => "mainnet",
            Self::Testnet => "testnet",
        }
    }
}

impl std::str::FromStr for Network {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|network| network.as_str() == value || network.params().name == value)
            .ok_or_else(|| format!("unknown network {value}; use mainnet or testnet"))
    }
}

/// Everything that tells one network's chain apart from another's. The networks share every other
/// consensus rule.
#[derive(Debug, Eq, PartialEq)]
pub struct ChainParams {
    pub network: Network,
    /// The wire identifier. Every header and signature commits to it, so it never changes.
    pub id: &'static str,
    /// The name people see.
    pub name: &'static str,
    pub genesis_timestamp: u64,
    /// Pinned like Bitcoin's genesis block, so nodes never mine it at startup. Re-pin with
    /// [`search_genesis_nonce`] whenever a genesis field or [`MAX_TARGET`] changes.
    pub genesis_nonce: u64,
    pub genesis_hash: Hash,
    /// The P2P port a node listens on and announces unless told otherwise. Not a consensus rule,
    /// but different ports let one host run a node of each network.
    pub p2p_port: u16,
    /// The first Ledger reference height (a candidate's `lottery_height`) at which version 4
    /// transactions, and with them spend conditions, are valid.
    pub transaction_v4_height: u64,
    /// The first Heartbeat height whose block hash is the double SHA-256 of an 80-byte header in
    /// Bitcoin's layout, so Stratum mining hardware can mine it, and whose header may split the
    /// Heartbeat payout over several addresses.
    pub stratum_pow_height: u64,
}

/// Mainnet started as the candidate network and kept its chain, and with it the wire identifier
/// `iuna-mainnet-candidate`.
pub const MAINNET: ChainParams = ChainParams {
    network: Network::Mainnet,
    id: "iuna-mainnet-candidate",
    name: "iuna-mainnet",
    genesis_timestamp: 1_794_077_841,
    p2p_port: 9444,
    #[cfg(not(any(test, feature = "e2e")))]
    transaction_v4_height: 46_600,
    #[cfg(any(test, feature = "e2e"))]
    transaction_v4_height: 5,
    #[cfg(not(any(test, feature = "e2e")))]
    stratum_pow_height: 49_700,
    #[cfg(any(test, feature = "e2e"))]
    stratum_pow_height: 3,
    #[cfg(not(any(test, feature = "e2e")))]
    genesis_nonce: 44_762_545,
    #[cfg(not(any(test, feature = "e2e")))]
    genesis_hash: [
        0x00, 0x00, 0x00, 0x15, 0xff, 0x94, 0x62, 0x4a, 0x51, 0xc0, 0x5e, 0x7b, 0xf5, 0x3e, 0x0b,
        0x83, 0x7b, 0xaf, 0x10, 0x5d, 0x9c, 0xf2, 0x8d, 0x0a, 0xf4, 0x99, 0x55, 0xf1, 0xa8, 0xb2,
        0x4f, 0xdb,
    ],
    #[cfg(any(test, feature = "e2e"))]
    genesis_nonce: 2_400,
    #[cfg(any(test, feature = "e2e"))]
    genesis_hash: [
        0x00, 0x09, 0x1d, 0x92, 0x9c, 0x05, 0x00, 0x40, 0x33, 0x7c, 0xf7, 0x2e, 0x17, 0xce, 0x02,
        0x70, 0xff, 0xd2, 0xeb, 0x2a, 0xf5, 0x70, 0xf6, 0xc4, 0x10, 0x5a, 0xb3, 0x5f, 0x72, 0xa4,
        0x2e, 0x6f,
    ],
};

/// A separate chain for trying things out. Its coins have no value and it may be restarted from a
/// new genesis.
pub const TESTNET: ChainParams = ChainParams {
    network: Network::Testnet,
    id: "iuna-testnet",
    name: "iuna-testnet",
    genesis_timestamp: 1_795_996_800,
    p2p_port: 19444,
    #[cfg(not(any(test, feature = "e2e")))]
    transaction_v4_height: 100,
    #[cfg(any(test, feature = "e2e"))]
    transaction_v4_height: 5,
    #[cfg(not(any(test, feature = "e2e")))]
    stratum_pow_height: 314,
    #[cfg(any(test, feature = "e2e"))]
    stratum_pow_height: 3,
    #[cfg(not(any(test, feature = "e2e")))]
    genesis_nonce: 32_969_314,
    #[cfg(not(any(test, feature = "e2e")))]
    genesis_hash: [
        0x00, 0x00, 0x00, 0x34, 0x3f, 0xb8, 0xb4, 0x99, 0x9c, 0x9c, 0x23, 0x85, 0xdd, 0x5d, 0x3b,
        0xd1, 0x46, 0xc1, 0x69, 0x91, 0x62, 0xa3, 0x34, 0xdb, 0x77, 0xe8, 0xcc, 0xe9, 0xf8, 0xbe,
        0x15, 0xfe,
    ],
    #[cfg(any(test, feature = "e2e"))]
    genesis_nonce: 6_881,
    #[cfg(any(test, feature = "e2e"))]
    genesis_hash: [
        0x00, 0x00, 0x96, 0x58, 0x54, 0x14, 0x7b, 0xad, 0xc3, 0x25, 0x98, 0xb3, 0x42, 0x4b, 0xfb,
        0xaf, 0xe1, 0x52, 0x15, 0x5e, 0xc1, 0x83, 0x98, 0xda, 0x0a, 0xc7, 0x89, 0xa7, 0x91, 0xff,
        0x1b, 0x86,
    ],
};

static SELECTED_NETWORK: std::sync::OnceLock<Network> = std::sync::OnceLock::new();

/// Chooses the network for this process, like Bitcoin Core's `SelectParams`. A node calls it once
/// at startup, before anything reads [`chain_params`].
pub fn select_network(network: Network) -> std::result::Result<(), String> {
    let selected = *SELECTED_NETWORK.get_or_init(|| network);
    if selected == network {
        Ok(())
    } else {
        Err(format!(
            "this process already runs on {}",
            selected.params().name
        ))
    }
}

/// The parameters of the network this process runs on; mainnet unless [`select_network`] chose
/// another.
pub fn chain_params() -> &'static ChainParams {
    SELECTED_NETWORK.get_or_init(|| Network::Mainnet).params()
}

const ZERO_HASH: Hash = [0; 32];

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConsensusError {
    Invalid(&'static str),
    Arithmetic,
}

impl std::fmt::Display for ConsensusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) => write!(f, "{message}"),
            Self::Arithmetic => f.write_str("consensus arithmetic overflow or underflow"),
        }
    }
}

impl std::error::Error for ConsensusError {}

type Result<T> = std::result::Result<T, ConsensusError>;

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct OutPoint {
    pub transaction_id: Hash,
    pub output_index: u32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Output {
    pub owner: Address,
    pub value: Amount,
}

/// The only signature scheme so far. Keys carry a scheme byte so another one, such as a
/// post-quantum scheme, can be added as a new value instead of a new encoding.
pub const SCHEME_ED25519: u8 = 0;

/// A public key together with the scheme its signatures use.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct KeyRef {
    pub scheme: u8,
    pub public_key: PublicKey,
}

impl KeyRef {
    pub fn ed25519(public_key: PublicKey) -> Self {
        Self {
            scheme: SCHEME_ED25519,
            public_key,
        }
    }

    fn put(&self, out: &mut Vec<u8>) {
        out.push(self.scheme);
        put_bytes(out, &self.public_key);
    }
}

/// Spendable by `recipient` with the preimage of `payment_hash`, or by `refund` from the Ledger
/// reference height `timeout_height` on. The hash is plain SHA-256 of a 32-byte preimage, as in
/// Bitcoin hash time-locked contracts, so one secret can lock both sides of an atomic swap.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HtlcCondition {
    pub payment_hash: Hash,
    pub recipient: KeyRef,
    pub refund: KeyRef,
    pub timeout_height: u64,
}

/// What an output's owner address commits to. An input reveals it when it spends the output.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Condition {
    Key(KeyRef),
    Htlc(HtlcCondition),
}

impl Condition {
    /// The owner address that commits to this condition. An Ed25519 key keeps the original
    /// address formula, so every output created before conditions existed stays spendable.
    pub fn address(&self) -> Address {
        match self {
            Self::Key(key) if key.scheme == SCHEME_ED25519 => {
                address_from_public_key(&key.public_key)
            }
            _ => tagged_hash(b"IUNA-CONDITION-v1", &self.canonical()),
        }
    }

    fn canonical(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.put(&mut out);
        out
    }

    fn put(&self, out: &mut Vec<u8>) {
        match self {
            Self::Key(key) => {
                out.push(0);
                key.put(out);
            }
            Self::Htlc(htlc) => {
                out.push(1);
                out.extend_from_slice(&htlc.payment_hash);
                htlc.recipient.put(out);
                htlc.refund.put(out);
                put_u64(out, htlc.timeout_height);
            }
        }
    }
}

/// The data that satisfies a [`Condition`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Witness {
    Key { signature: Vec<u8> },
    HtlcClaim { preimage: Hash, signature: Vec<u8> },
    HtlcRefund { signature: Vec<u8> },
}

impl Witness {
    fn tag(&self) -> u8 {
        match self {
            Self::Key { .. } => 0,
            Self::HtlcClaim { .. } => 1,
            Self::HtlcRefund { .. } => 2,
        }
    }

    /// Canonical Ed25519 signature bytes. A vector is used because serde does not encode a
    /// portable fixed array larger than 32 bytes; validation requires exactly 64 bytes.
    pub fn signature(&self) -> &[u8] {
        match self {
            Self::Key { signature }
            | Self::HtlcClaim { signature, .. }
            | Self::HtlcRefund { signature } => signature,
        }
    }

    pub fn signature_mut(&mut self) -> &mut Vec<u8> {
        match self {
            Self::Key { signature }
            | Self::HtlcClaim { signature, .. }
            | Self::HtlcRefund { signature } => signature,
        }
    }

    fn put_body(&self, out: &mut Vec<u8>) {
        if let Self::HtlcClaim { preimage, .. } = self {
            out.extend_from_slice(preimage);
        }
        put_bytes(out, self.signature());
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(from = "InputJson", into = "InputJson")]
pub struct Input {
    pub previous_output: OutPoint,
    pub condition: Condition,
    pub witness: Witness,
}

impl Input {
    /// An unsigned input that spends an output owned by an Ed25519 key.
    pub fn key(previous_output: OutPoint, public_key: PublicKey) -> Self {
        Self {
            previous_output,
            condition: Condition::Key(KeyRef::ed25519(public_key)),
            witness: Witness::Key {
                signature: Vec::new(),
            },
        }
    }

    /// The Ed25519 key of an input in the original form: a key condition with a key witness.
    /// Only such inputs exist in transactions before version 4.
    pub fn legacy_key(&self) -> Option<&PublicKey> {
        match (&self.condition, &self.witness) {
            (Condition::Key(key), Witness::Key { .. }) if key.scheme == SCHEME_ED25519 => {
                Some(&key.public_key)
            }
            _ => None,
        }
    }

    /// The key that must sign this input, for the branch its witness takes. `None` when the
    /// witness does not fit the condition.
    pub fn signer(&self) -> Option<&KeyRef> {
        match (&self.condition, &self.witness) {
            (Condition::Key(key), Witness::Key { .. }) => Some(key),
            (Condition::Htlc(htlc), Witness::HtlcClaim { .. }) => Some(&htlc.recipient),
            (Condition::Htlc(htlc), Witness::HtlcRefund { .. }) => Some(&htlc.refund),
            _ => None,
        }
    }

    /// The owner address of the output this input claims to spend.
    pub fn owner(&self) -> Address {
        self.condition.address()
    }

    pub fn signature(&self) -> &[u8] {
        self.witness.signature()
    }

    pub fn signature_mut(&mut self) -> &mut Vec<u8> {
        self.witness.signature_mut()
    }
}

/// The stored and relayed JSON form of an input. An Ed25519 key input keeps the shape it had
/// before conditions existed, so stored blocks decode unchanged; other inputs name their
/// condition and witness.
#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum InputJson {
    Key(KeyInputJson),
    Conditioned(ConditionedInputJson),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct KeyInputJson {
    previous_output: OutPoint,
    public_key: PublicKey,
    signature: Vec<u8>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ConditionedInputJson {
    previous_output: OutPoint,
    condition: Condition,
    witness: Witness,
}

impl From<InputJson> for Input {
    fn from(json: InputJson) -> Self {
        match json {
            InputJson::Key(input) => Self {
                previous_output: input.previous_output,
                condition: Condition::Key(KeyRef::ed25519(input.public_key)),
                witness: Witness::Key {
                    signature: input.signature,
                },
            },
            InputJson::Conditioned(input) => Self {
                previous_output: input.previous_output,
                condition: input.condition,
                witness: input.witness,
            },
        }
    }
}

impl From<Input> for InputJson {
    fn from(input: Input) -> Self {
        match (input.condition, input.witness) {
            (Condition::Key(key), Witness::Key { signature }) if key.scheme == SCHEME_ED25519 => {
                Self::Key(KeyInputJson {
                    previous_output: input.previous_output,
                    public_key: key.public_key,
                    signature,
                })
            }
            (condition, witness) => Self::Conditioned(ConditionedInputJson {
                previous_output: input.previous_output,
                condition,
                witness,
            }),
        }
    }
}

/// The network a signature is valid on, so it cannot be replayed on a fork or relaunch that shares
/// the same outpoints.
#[derive(Clone, Copy)]
struct SigningScope<'a> {
    network_id: &'a str,
    genesis_hash: &'a Hash,
}

impl SigningScope<'static> {
    fn network() -> Self {
        let params = chain_params();
        Self {
            network_id: params.id,
            genesis_hash: &params.genesis_hash,
        }
    }
}

/// Input values are signed so a wallet that was told a wrong value by its node produces an invalid
/// signature, instead of silently paying the difference as a fee.
#[cfg(test)]
fn signing_digest(
    domain: &[u8],
    scope: SigningScope<'_>,
    unsigned: &[u8],
    input_values: &[Amount],
    input_index: usize,
) -> Result<Hash> {
    SigningDigests::new(domain, scope, unsigned, input_values).digest(input_index)
}

/// The signing digests of one object's inputs. Each is
/// `tagged_hash(domain, scope || unsigned || input values || input index)`. Everything before the
/// index is the same for every input and so is the length prefix, so that part is hashed once:
/// hashing it per input made checking an object quadratic in its number of inputs.
pub struct SigningDigests {
    prefix: Sha256,
}

impl SigningDigests {
    fn new(
        domain: &[u8],
        scope: SigningScope<'_>,
        unsigned: &[u8],
        input_values: &[Amount],
    ) -> Self {
        let mut shared = Vec::new();
        put_bytes(&mut shared, scope.network_id.as_bytes());
        shared.extend_from_slice(scope.genesis_hash);
        shared.extend_from_slice(unsigned);
        for value in input_values {
            put_u64(&mut shared, *value);
        }
        let mut prefix = Sha256::new();
        put_bytes_to_hasher(&mut prefix, domain);
        prefix.update((shared.len() as u64 + 4).to_be_bytes());
        prefix.update(&shared);
        Self { prefix }
    }

    pub fn digest(&self, input_index: usize) -> Result<Hash> {
        let index = u32::try_from(input_index).map_err(|_| ConsensusError::Arithmetic)?;
        let mut hasher = self.prefix.clone();
        hasher.update(index.to_be_bytes());
        Ok(hasher.finalize().into())
    }
}

/// The values of `points` in `utxos`, in order, as signing digests need them.
pub fn input_values<'a>(
    utxos: &BTreeMap<OutPoint, Output>,
    points: impl IntoIterator<Item = &'a OutPoint>,
    missing: &'static str,
) -> Result<Vec<Amount>> {
    points
        .into_iter()
        .map(|point| {
            utxos
                .get(point)
                .map(|output| output.value)
                .ok_or(ConsensusError::Invalid(missing))
        })
        .collect()
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Transaction {
    pub version: u16,
    pub inputs: Vec<Input>,
    pub outputs: Vec<Output>,
}

impl Transaction {
    pub fn id(&self) -> Hash {
        tagged_hash(b"IUNA-TX-v1", &self.canonical(true))
    }

    /// `input_values` holds the value of each spent output, in input order.
    pub fn signing_digest(&self, input_index: usize, input_values: &[Amount]) -> Result<Hash> {
        if input_index >= self.inputs.len() {
            return Err(ConsensusError::Invalid(
                "transaction signing input does not match its inputs",
            ));
        }
        self.signing_digests(input_values)?.digest(input_index)
    }

    /// The digests of every input at once; signing or checking all inputs should use this.
    pub fn signing_digests(&self, input_values: &[Amount]) -> Result<SigningDigests> {
        if input_values.len() != self.inputs.len() {
            return Err(ConsensusError::Invalid(
                "transaction signing input does not match its inputs",
            ));
        }
        let domain: &[u8] = if self.legacy_layout() {
            b"IUNA-TX-SIGN-v1"
        } else {
            b"IUNA-TX-SIGN-v2"
        };
        Ok(SigningDigests::new(
            domain,
            SigningScope::network(),
            &self.canonical(false),
            input_values,
        ))
    }

    pub fn canonical_size(&self) -> usize {
        self.canonical(true).len()
    }

    /// Whether this transaction uses the encoding from before version 4. That encoding can only
    /// express Ed25519 key inputs, so any other input selects the version 4 encoding even in an
    /// older version. See [`Self::has_unambiguous_layout`] for what that means for IDs.
    fn legacy_layout(&self) -> bool {
        self.version < TRANSACTION_VERSION
            && self.inputs.iter().all(|input| input.legacy_key().is_some())
    }

    /// Whether the ID stands for this transaction alone. The encoding does not mark its layout, so
    /// an older version in the version 4 layout can have the bytes, and with them the ID, of
    /// another transaction in the old layout. Such a transaction is never valid.
    pub fn has_unambiguous_layout(&self) -> bool {
        self.version >= TRANSACTION_VERSION || self.legacy_layout()
    }

    /// The signed encoding (`include_signatures == false`) of a version 4 transaction commits to
    /// each input's full condition and to its witness tag, so a signature covers the branch it
    /// spends. It leaves out signatures and preimages; a preimage cannot be changed anyway, as its
    /// hash is part of the condition.
    fn canonical(&self, include_signatures: bool) -> Vec<u8> {
        let legacy = self.legacy_layout();
        let mut out = Vec::new();
        put_u16(&mut out, self.version);
        put_u32(&mut out, self.inputs.len() as u32);
        for input in &self.inputs {
            put_outpoint(&mut out, &input.previous_output);
            match input.legacy_key() {
                Some(public_key) if legacy => {
                    out.extend_from_slice(public_key);
                    if include_signatures {
                        put_bytes(&mut out, input.signature());
                    }
                }
                _ => {
                    input.condition.put(&mut out);
                    out.push(input.witness.tag());
                    if include_signatures {
                        input.witness.put_body(&mut out);
                    }
                }
            }
        }
        put_u32(&mut out, self.outputs.len() as u32);
        for output in &self.outputs {
            put_output(&mut out, output);
        }
        out
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TicketInput {
    pub previous_output: OutPoint,
    pub public_key: PublicKey,
    pub signature: Vec<u8>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TicketTransaction {
    pub version: u16,
    pub inputs: Vec<TicketInput>,
    pub budget: Amount,
    pub duration: u64,
    pub mining_public_key: PublicKey,
    pub lottery_seed: Hash,
    pub change: Option<Output>,
}

impl TicketTransaction {
    pub fn id(&self) -> Hash {
        tagged_hash(b"IUNA-TICKET-v1", &self.canonical(true))
    }

    /// `input_values` holds the value of each spent output, in input order.
    pub fn signing_digest(&self, input_index: usize, input_values: &[Amount]) -> Result<Hash> {
        if input_index >= self.inputs.len() {
            return Err(ConsensusError::Invalid(
                "ticket signing input does not match its inputs",
            ));
        }
        self.signing_digests(input_values)?.digest(input_index)
    }

    /// The digests of every input at once; signing or checking all inputs should use this.
    pub fn signing_digests(&self, input_values: &[Amount]) -> Result<SigningDigests> {
        if input_values.len() != self.inputs.len() {
            return Err(ConsensusError::Invalid(
                "ticket signing input does not match its inputs",
            ));
        }
        Ok(SigningDigests::new(
            b"IUNA-TICKET-SIGN-v1",
            SigningScope::network(),
            &self.canonical(false),
            input_values,
        ))
    }

    pub fn canonical_size(&self) -> usize {
        self.canonical(true).len()
    }

    fn canonical(&self, include_signatures: bool) -> Vec<u8> {
        let mut out = Vec::new();
        put_u16(&mut out, self.version);
        put_u32(&mut out, self.inputs.len() as u32);
        for input in &self.inputs {
            put_outpoint(&mut out, &input.previous_output);
            out.extend_from_slice(&input.public_key);
            if include_signatures {
                put_bytes(&mut out, &input.signature);
            }
        }
        put_u64(&mut out, self.budget);
        put_u64(&mut out, self.duration);
        out.extend_from_slice(&self.mining_public_key);
        out.extend_from_slice(&self.lottery_seed);
        match &self.change {
            Some(change) => {
                out.push(1);
                put_output(&mut out, change);
            }
            None => out.push(0),
        }
        out
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CandidateHeader {
    pub version: u16,
    pub lottery_heartbeat: Hash,
    pub lottery_height: u64,
    pub parent_anchor: Hash,
    pub ticket_id: Hash,
    pub slot: u64,
    pub lottery_output: Hash,
    pub transactions_root: Hash,
    /// Ed25519 signature by the winning ticket's mining key. The canonical deadline fallback is
    /// deliberately unsigned; every non-empty candidate must carry exactly one valid signature.
    pub signature: Vec<u8>,
}

impl CandidateHeader {
    pub fn hash(&self) -> Hash {
        tagged_hash(b"IUNA-LEDGER-CANDIDATE-v2", &self.canonical(true))
    }

    pub fn signing_digest(&self) -> Hash {
        let mut out = Vec::new();
        put_bytes(&mut out, chain_params().id.as_bytes());
        out.extend_from_slice(&chain_params().genesis_hash);
        out.extend_from_slice(&self.canonical(false));
        tagged_hash(b"IUNA-LEDGER-CANDIDATE-SIGN-v1", &out)
    }

    fn canonical(&self, include_signature: bool) -> Vec<u8> {
        let mut out = Vec::new();
        put_u16(&mut out, self.version);
        out.extend_from_slice(&self.lottery_heartbeat);
        put_u64(&mut out, self.lottery_height);
        out.extend_from_slice(&self.parent_anchor);
        out.extend_from_slice(&self.ticket_id);
        put_u64(&mut out, self.slot);
        out.extend_from_slice(&self.lottery_output);
        out.extend_from_slice(&self.transactions_root);
        if include_signature {
            put_bytes(&mut out, &self.signature);
        }
        out
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Sidecar {
    pub header: CandidateHeader,
    pub transactions: Vec<Transaction>,
}

impl Sidecar {
    pub fn canonical_size(&self) -> usize {
        self.canonical().len()
    }

    fn canonical(&self) -> Vec<u8> {
        let mut out = self.header.canonical(true);
        put_u32(&mut out, self.transactions.len() as u32);
        for transaction in &self.transactions {
            put_bytes(&mut out, &transaction.canonical(true));
        }
        out
    }
}

/// One address's part of a Heartbeat payout, in basis points of its total. Whatever the shares of
/// a header leave goes to its miner key, so a pool keeps its fee by naming only its miners.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RewardShare {
    pub address: Address,
    pub basis_points: u16,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct HeartbeatHeader {
    pub protocol_version: u16,
    pub network: String,
    pub height: u64,
    pub parent: Option<Hash>,
    pub timestamp: u64,
    pub target: Hash,
    pub nonce: u64,
    pub miner_public_key: PublicKey,
    pub tickets_root: Hash,
    pub candidate_hash: Option<Hash>,
    pub post_state_root: Hash,
    pub payout_commitment: Hash,
    /// The version field of the 80-byte Stratum header; miners may roll any of its bits. Zero
    /// before [`ChainParams::stratum_pow_height`].
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub block_version: u32,
    /// Extranonce 1 and 2 of the Stratum coinbase, in that order. Zero before activation.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub extranonce: u64,
    /// Addresses paid a part of the Heartbeat payout; empty pays it all to the miner key. Only
    /// from activation on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reward_split: Vec<RewardShare>,
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

impl HeartbeatHeader {
    pub fn hash(&self) -> Hash {
        if self.uses_stratum_pow() {
            let mut hash = sha256d(&self.stratum_header());
            hash.reverse();
            return hash;
        }
        tagged_hash(b"IUNA-HEARTBEAT-v1", &self.canonical())
    }

    /// Whether this header is mined as an 80-byte Stratum header, see
    /// [`ChainParams::stratum_pow_height`].
    pub fn uses_stratum_pow(&self) -> bool {
        self.height >= chain_params().stratum_pow_height
    }

    /// Every field the 80-byte header does not carry itself. The coinbase commits to it, so the
    /// header's Merkle root covers the whole iuna header.
    pub fn work_commitment(&self) -> Hash {
        let mut out = Vec::new();
        put_u16(&mut out, self.protocol_version);
        put_bytes(&mut out, self.network.as_bytes());
        put_u64(&mut out, self.height);
        put_optional_hash(&mut out, self.parent);
        out.extend_from_slice(&self.target);
        out.extend_from_slice(&self.miner_public_key);
        out.extend_from_slice(&self.tickets_root);
        put_optional_hash(&mut out, self.candidate_hash);
        out.extend_from_slice(&self.post_state_root);
        out.extend_from_slice(&self.payout_commitment);
        put_reward_split(&mut out, &self.reward_split);
        tagged_hash(b"IUNA-HEARTBEAT-WORK-v1", &out)
    }

    /// The Stratum coinbase before and after its 8 extranonce bytes. It is shaped like a Bitcoin
    /// coinbase, so mining firmware that decodes it for display finds the height where BIP34
    /// puts it, and its single output is an empty `OP_RETURN`: payouts follow iuna's own rules.
    pub fn coinbase_parts(&self) -> (Vec<u8>, Vec<u8>) {
        let mut prefix = Vec::with_capacity(COINBASE_PREFIX_BYTES);
        prefix.extend_from_slice(&1u32.to_le_bytes());
        prefix.push(1);
        prefix.extend_from_slice(&ZERO_HASH);
        prefix.extend_from_slice(&u32::MAX.to_le_bytes());
        prefix.push(COINBASE_SCRIPT_SIG_BYTES);
        prefix.push(4);
        prefix.extend_from_slice(&(self.height as u32).to_le_bytes());
        prefix.push(32);
        prefix.extend_from_slice(&self.work_commitment());
        prefix.push(8);
        let mut suffix = Vec::with_capacity(COINBASE_SUFFIX_BYTES);
        suffix.extend_from_slice(&u32::MAX.to_le_bytes());
        suffix.push(1);
        suffix.extend_from_slice(&0u64.to_le_bytes());
        suffix.push(1);
        suffix.push(0x6a);
        suffix.extend_from_slice(&0u32.to_le_bytes());
        (prefix, suffix)
    }

    /// The 80-byte Stratum header: Bitcoin's layout, with the parent in Bitcoin's internal byte
    /// order and the coinbase hash as the Merkle root.
    pub fn stratum_header(&self) -> [u8; 80] {
        let (prefix, suffix) = self.coinbase_parts();
        stratum_header_from(
            self.block_version,
            &self.parent.unwrap_or(ZERO_HASH),
            &coinbase_merkle_root(&prefix, self.extranonce, &suffix),
            self.timestamp as u32,
            compact_target(&self.target),
            self.nonce as u32,
        )
    }

    fn canonical(&self) -> Vec<u8> {
        let mut out = Vec::new();
        put_u16(&mut out, self.protocol_version);
        put_bytes(&mut out, self.network.as_bytes());
        put_u64(&mut out, self.height);
        match self.parent {
            Some(parent) => {
                out.push(1);
                out.extend_from_slice(&parent);
            }
            None => out.push(0),
        }
        put_u64(&mut out, self.timestamp);
        out.extend_from_slice(&self.target);
        put_u64(&mut out, self.nonce);
        out.extend_from_slice(&self.miner_public_key);
        out.extend_from_slice(&self.tickets_root);
        match self.candidate_hash {
            Some(hash) => {
                out.push(1);
                out.extend_from_slice(&hash);
            }
            None => out.push(0),
        }
        out.extend_from_slice(&self.post_state_root);
        out.extend_from_slice(&self.payout_commitment);
        // Before activation these fields must be empty and the encoding stays as it was, so the
        // hashes of existing blocks do not change.
        if self.uses_stratum_pow() {
            put_u32(&mut out, self.block_version);
            put_u64(&mut out, self.extranonce);
            put_reward_split(&mut out, &self.reward_split);
        }
        out
    }
}

/// Coinbase bytes before the extranonce: version, input count, null prevout, script length and
/// the script's height and commitment pushes plus the extranonce push opcode.
const COINBASE_PREFIX_BYTES: usize = 4 + 1 + 36 + 1 + 5 + 33 + 1;
/// Sequence, output count, one empty `OP_RETURN` output and the lock time.
const COINBASE_SUFFIX_BYTES: usize = 4 + 1 + 8 + 2 + 4;
/// Height push (5 bytes), commitment push (33 bytes) and extranonce push (9 bytes).
const COINBASE_SCRIPT_SIG_BYTES: u8 = 5 + 33 + 9;

/// The block version this node's own templates start from: BIP9's top bits, which mining
/// firmware expects. The bits it rolls are its own business.
pub const STRATUM_BLOCK_VERSION: u32 = 0x2000_0000;
/// Most addresses one header may split its Heartbeat payout over.
pub const MAX_REWARD_SHARES: usize = 64;
/// The whole payout in [`RewardShare::basis_points`].
pub const REWARD_SHARE_DENOMINATOR: u16 = 10_000;

pub fn sha256d(bytes: &[u8]) -> Hash {
    Sha256::digest(Sha256::digest(bytes)).into()
}

/// The Merkle root of a block whose only transaction is this coinbase: its double SHA-256.
pub fn coinbase_merkle_root(prefix: &[u8], extranonce: u64, suffix: &[u8]) -> Hash {
    let mut hasher = Sha256::new();
    hasher.update(prefix);
    hasher.update(extranonce.to_be_bytes());
    hasher.update(suffix);
    Sha256::digest(hasher.finalize()).into()
}

/// Bitcoin's 80-byte header. `parent` is an iuna block hash, which is Bitcoin's display order, so
/// it is reversed into the internal order the header holds.
pub fn stratum_header_from(
    version: u32,
    parent: &Hash,
    merkle_root: &Hash,
    time: u32,
    bits: u32,
    nonce: u32,
) -> [u8; 80] {
    let mut header = [0; 80];
    header[..4].copy_from_slice(&version.to_le_bytes());
    let mut previous = *parent;
    previous.reverse();
    header[4..36].copy_from_slice(&previous);
    header[36..68].copy_from_slice(merkle_root);
    header[68..72].copy_from_slice(&time.to_le_bytes());
    header[72..76].copy_from_slice(&bits.to_le_bytes());
    header[76..].copy_from_slice(&nonce.to_le_bytes());
    header
}

/// Bitcoin's compact `nBits` encoding of a target, as `GetCompact` computes it. It rounds down,
/// so it only informs miners; blocks are checked against the exact target.
pub fn compact_target(target: &Hash) -> u32 {
    let Some(first) = target.iter().position(|byte| *byte != 0) else {
        return 0;
    };
    let mut size = (32 - first) as u32;
    let byte = |index: usize| target.get(index).copied().map_or(0, u32::from);
    let mut mantissa = (byte(first) << 16) | (byte(first + 1) << 8) | byte(first + 2);
    if mantissa & 0x0080_0000 != 0 {
        mantissa >>= 8;
        size += 1;
    }
    (size << 24) | mantissa
}

fn put_optional_hash(out: &mut Vec<u8>, hash: Option<Hash>) {
    match hash {
        Some(hash) => {
            out.push(1);
            out.extend_from_slice(&hash);
        }
        None => out.push(0),
    }
}

fn put_reward_split(out: &mut Vec<u8>, shares: &[RewardShare]) {
    put_u32(out, shares.len() as u32);
    for share in shares {
        out.extend_from_slice(&share.address);
        put_u16(out, share.basis_points);
    }
}

/// A reward split has one encoding: at most [`MAX_REWARD_SHARES`] strictly ascending addresses,
/// none with zero basis points, together at most the whole payout.
pub fn check_reward_split(shares: &[RewardShare]) -> Result<()> {
    if shares.len() > MAX_REWARD_SHARES
        || shares.iter().any(|share| share.basis_points == 0)
        || shares
            .windows(2)
            .any(|pair| pair[0].address >= pair[1].address)
        || shares
            .iter()
            .map(|share| u32::from(share.basis_points))
            .sum::<u32>()
            > u32::from(REWARD_SHARE_DENOMINATOR)
    {
        return Err(ConsensusError::Invalid("invalid reward split"));
    }
    Ok(())
}

/// The outputs of a Heartbeat payout of `total`: each share rounded down at its index, then what
/// is left at the next index for the miner key. Without shares that is index 0, as before. Zero
/// outputs are left out.
pub fn heartbeat_payout_outputs(
    miner: &PublicKey,
    shares: &[RewardShare],
    total: Amount,
) -> Result<Vec<(u32, Output)>> {
    let mut outputs = Vec::with_capacity(shares.len() + 1);
    let mut remainder = total;
    for (index, share) in shares.iter().enumerate() {
        let value = u64::try_from(
            u128::from(total) * u128::from(share.basis_points)
                / u128::from(REWARD_SHARE_DENOMINATOR),
        )
        .map_err(|_| ConsensusError::Arithmetic)?;
        remainder = remainder
            .checked_sub(value)
            .ok_or(ConsensusError::Arithmetic)?;
        if value > 0 {
            outputs.push((
                index as u32,
                Output {
                    owner: share.address,
                    value,
                },
            ));
        }
    }
    if remainder > 0 {
        outputs.push((
            shares.len() as u32,
            Output {
                owner: address_from_public_key(miner),
                value: remainder,
            },
        ));
    }
    Ok(outputs)
}

/// The fields that exist only in Stratum headers are empty before activation, and from then on
/// fit their 32-bit header fields. Without this an old block would have other encodings with the
/// same hash.
fn check_header_encoding(header: &HeartbeatHeader) -> Result<()> {
    if !header.uses_stratum_pow() {
        if header.block_version != 0 || header.extranonce != 0 || !header.reward_split.is_empty() {
            return Err(ConsensusError::Invalid(
                "Stratum header fields before activation",
            ));
        }
        return Ok(());
    }
    if header.parent.is_none()
        || header.timestamp > u64::from(u32::MAX)
        || header.nonce > u64::from(u32::MAX)
    {
        return Err(ConsensusError::Invalid(
            "header field does not fit the Stratum header",
        ));
    }
    check_reward_split(&header.reward_split)
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HeartbeatBlock {
    pub header: HeartbeatHeader,
    pub tickets: Vec<TicketTransaction>,
    pub sidecar: Option<Sidecar>,
}

impl HeartbeatBlock {
    pub fn hash(&self) -> Hash {
        self.header.hash()
    }

    pub fn canonical_size(&self) -> usize {
        let mut bytes = self.header.canonical();
        put_u32(&mut bytes, self.tickets.len() as u32);
        for ticket in &self.tickets {
            put_bytes(&mut bytes, &ticket.canonical(true));
        }
        bytes.len()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TrackedTicket {
    pub id: Hash,
    pub included_height: u64,
    pub budget: Amount,
    pub duration: u64,
    pub mining_public_key: PublicKey,
    pub lottery_seed: Hash,
}

impl TrackedTicket {
    pub fn lifecycle_length(&self) -> u64 {
        ticket_lifecycle_length(self.duration)
    }

    pub fn payout_at(&self, offset: u64) -> Result<Amount> {
        if offset >= self.lifecycle_length() {
            return Err(ConsensusError::Invalid("ticket payout offset out of range"));
        }
        let length = self.lifecycle_length();
        let quotient = self.budget / length;
        let remainder = self.budget % length;
        Ok(quotient + u64::from(offset < remainder))
    }

    pub fn remaining_after(&self, processed: u64) -> Result<Amount> {
        if processed > self.lifecycle_length() {
            return Err(ConsensusError::Invalid(
                "ticket processed count out of range",
            ));
        }
        let quotient = self.budget / self.lifecycle_length();
        let remainder = self.budget % self.lifecycle_length();
        let paid = checked_add(checked_mul(quotient, processed)?, processed.min(remainder))?;
        self.budget
            .checked_sub(paid)
            .ok_or(ConsensusError::Arithmetic)
    }

    pub fn slot_at(&self, height: u64) -> Option<u64> {
        let first = self.included_height.checked_add(TICKET_CONFIRMATIONS)?;
        let slot = height.checked_sub(first)?;
        (slot < self.duration).then_some(slot)
    }

    pub fn weight_at(&self, height: u64) -> Option<Amount> {
        let slot = self.slot_at(height)?;
        let quotient = self.budget / self.duration;
        let remainder = self.budget % self.duration;
        Some(quotient + u64::from(slot < remainder))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Heartbeat {
    pub height: u64,
    pub hash: Hash,
    pub parent_anchor: Hash,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ConsensusState {
    pub height: u64,
    pub tip: Hash,
    pub tip_timestamp: u64,
    pub tip_target: Hash,
    pub genesis_timestamp: u64,
    pub utxos: BTreeMap<OutPoint, Output>,
    pub tickets: BTreeMap<Hash, TrackedTicket>,
    pub heartbeats: Vec<Heartbeat>,
    pub ledger_parent_anchor: Hash,
    pub ledger_blocks: u64,
    pub minted: Amount,
    pub chainwork: BigUint,
    pub recent_timestamps: Vec<u64>,
}

/// Full post-states kept below the active tip. Older ones are rebuilt on demand.
const STATE_WINDOW: u64 = 256;
/// Closest spacing of the older states kept as replay starting points. See `checkpoint_kept`.
const STATE_CHECKPOINT_INTERVAL: u64 = 256;

/// Memory for fork blocks waiting to prove their work. A heavier branch that needs more than this
/// cannot activate, but the limit has to hold against blocks that cost next to nothing to mine.
const MAX_DEFERRED_BYTES: usize = 256 * 1024 * 1024;
/// Hashes of heavy branches that failed validation, which must not earn a second replay for free.
const MAX_REJECTED_BLOCKS: usize = 1_024;

/// Whether the checkpoint at `height` is still kept below `tip`. The allowed spacing doubles each
/// time a checkpoint's age does, so checkpoints sit at 1/2, 3/4, 7/8 of the chain and their count
/// grows with log2 of its height. They never move: as the chain grows, every other one is dropped.
/// A rebuild therefore costs about as many blocks as its distance to the tip, which is the same
/// order as the reorg that asks for it. `interval` must be a power of two.
fn checkpoint_kept(height: u64, tip: u64, interval: u64) -> bool {
    let age = tip.saturating_sub(height);
    let spacing = age.checked_ilog2().map_or(1, |exponent| 1 << exponent);
    height.is_multiple_of(spacing.max(interval))
}

/// Where `Chain` puts checkpoint states once they leave memory. Implementations report their own
/// failures: a lost checkpoint only means a longer replay from the one before it.
pub trait StateArchive: std::fmt::Debug + Send + Sync {
    fn put(&self, state: &ConsensusState);
    fn get(&self, hash: &Hash) -> Option<ConsensusState>;
    /// Drop every checkpoint whose height `keep` refuses.
    fn retain(&self, keep: &dyn Fn(u64) -> bool);
}

/// A block on a fork whose parent state is not at hand. Rebuilding that state is the expensive
/// part of validation, so it waits until the branch has more work than the active one.
#[derive(Clone, Debug)]
struct DeferredBlock {
    block: HeartbeatBlock,
    chainwork: BigUint,
}

/// In-memory chain index. Persistence and P2P are adapters around this type. Blocks are kept for
/// the whole chain. Post-states stay in memory for recent blocks only, because each one is a full
/// UTXO set. Older checkpoints move to the archive, or stay here without one. Every other state
/// is a deterministic replay away, so a higher-work branch from any depth still switches
/// Heartbeat, Ledger, tickets, payouts and UTXOs atomically.
#[derive(Clone, Debug)]
pub struct Chain {
    blocks: BTreeMap<Hash, HeartbeatBlock>,
    states: BTreeMap<Hash, ConsensusState>,
    active_tip: Hash,
    state_window: u64,
    state_checkpoint_interval: u64,
    archive: Option<Arc<dyn StateArchive>>,
    replay_height: u64,
    chainwork: BTreeMap<Hash, BigUint>,
    deferred: BTreeMap<Hash, DeferredBlock>,
    deferred_bytes: usize,
    rejected: BTreeSet<Hash>,
}

impl Chain {
    pub fn from_genesis() -> Result<Self> {
        let (genesis, state) = pinned_genesis()?;
        Ok(Self {
            chainwork: BTreeMap::from([(state.tip, state.chainwork.clone())]),
            blocks: BTreeMap::from([(genesis.hash(), genesis)]),
            states: BTreeMap::from([(state.tip, state)]),
            active_tip: chain_params().genesis_hash,
            state_window: STATE_WINDOW,
            state_checkpoint_interval: STATE_CHECKPOINT_INTERVAL,
            archive: None,
            replay_height: 0,
            deferred: BTreeMap::new(),
            deferred_bytes: 0,
            rejected: BTreeSet::new(),
        })
    }

    pub fn with_state_archive(mut self, archive: Arc<dyn StateArchive>) -> Self {
        self.archive = Some(archive);
        self
    }

    /// Announce the height a replay will reach, so it skips checkpoints that would not survive it.
    pub fn expect_replay_to(&mut self, height: u64) {
        self.replay_height = height;
    }

    #[cfg(test)]
    pub(crate) fn with_state_retention(mut self, window: u64, checkpoint_interval: u64) -> Self {
        self.state_window = window;
        self.state_checkpoint_interval = checkpoint_interval;
        self
    }

    pub fn tip_hash(&self) -> Hash {
        self.active_tip
    }

    pub fn tip(&self) -> &ConsensusState {
        self.states
            .get(&self.active_tip)
            .expect("active tip is always indexed")
    }

    /// The post-state of an indexed block, rebuilt from the nearest kept ancestor when needed.
    pub fn state(&self, hash: &Hash) -> Option<Cow<'_, ConsensusState>> {
        let mut missing = Vec::new();
        let mut cursor = *hash;
        let kept = loop {
            if let Some(state) = self.states.get(&cursor) {
                break Cow::Borrowed(state);
            }
            let block = self.blocks.get(&cursor)?;
            if let Some(state) = self.archived_state(block) {
                break Cow::Owned(state);
            }
            missing.push(block);
            cursor = block.header.parent?;
        };
        let mut state = kept;
        for block in missing.into_iter().rev() {
            state = self.child_state(&state, block)?;
        }
        Some(state)
    }

    /// A row that disagrees with its header is passed over like a missing one. Genesis always
    /// stays in memory, which leaves replay a starting point.
    fn archived_state(&self, block: &HeartbeatBlock) -> Option<ConsensusState> {
        let tip = self.tip().height;
        if !checkpoint_kept(block.header.height, tip, self.state_checkpoint_interval) {
            return None;
        }
        let hash = block.hash();
        let state = self.archive.as_ref()?.get(&hash)?;
        (state.tip == hash
            && state.height == block.header.height
            && state.state_root() == block.header.post_state_root)
            .then_some(state)
    }

    /// A state that is at hand without replay, for checks that must stay cheap for strangers.
    pub fn kept_state(&self, hash: &Hash) -> Option<&ConsensusState> {
        self.states.get(hash)
    }

    /// The post-state of `block` from its parent's state. Walking a range this way replays each
    /// block once, where calling `state` per block could replay a whole checkpoint interval.
    pub fn child_state(
        &self,
        parent: &ConsensusState,
        block: &HeartbeatBlock,
    ) -> Option<Cow<'_, ConsensusState>> {
        match self.states.get(&block.hash()) {
            Some(state) => Some(Cow::Borrowed(state)),
            None => apply_block(parent, block, u64::MAX).ok().map(Cow::Owned),
        }
    }

    pub fn block(&self, hash: &Hash) -> Option<&HeartbeatBlock> {
        self.blocks.get(hash)
    }

    /// Whether this chain already holds `hash`, indexed or deferred until its branch outweighs the
    /// tip. Either way, fetching it again from a peer would only return a duplicate.
    pub fn has_block(&self, hash: &Hash) -> bool {
        self.blocks.contains_key(hash) || self.deferred.contains_key(hash)
    }

    /// Validate and index a block. Returns true only when strict additional chainwork makes this
    /// branch active; equal-work branches within the state window remain available but never
    /// replace the current tip. A block whose parent lies behind that window, because its state
    /// would need a replay or is only kept as genesis or a checkpoint, is held back until its
    /// branch outweighs the active one, so the cost falls on whoever asks for it.
    pub fn submit(&mut self, block: HeartbeatBlock, now: u64) -> Result<bool> {
        let parent_hash = block
            .header
            .parent
            .ok_or(ConsensusError::Invalid("cannot submit a second genesis"))?;
        let hash = block.hash();
        if self.blocks.contains_key(&hash) || self.deferred.contains_key(&hash) {
            return Ok(false);
        }
        if self.rejected.contains(&hash) {
            return Err(ConsensusError::Invalid("block was already rejected"));
        }
        // Headers are enough for these checks, so a peer cannot get past them on a self-chosen
        // target or without any work at all.
        check_proof_of_work(&block.header)?;
        if block.header.target != self.child_target(&parent_hash)? {
            return Err(ConsensusError::Invalid("incorrect ASERT target"));
        }
        if self.live_state(&parent_hash).is_some() {
            // Past these checks the hash pins the body and the clock has had its say, so a block
            // that still fails is invalid for everyone. Remembering it means one proof of work
            // buys one full validation, not one per resubmission.
            self.check_deferrable(&block, now)?;
            let result = self.index_block(block, now);
            if result.is_err() {
                self.remember_rejected(hash);
            }
            result
        } else {
            self.check_deferrable(&block, now)?;
            self.defer_block(block)
        }
    }

    /// The state of `hash` if it lies inside the window behind the tip. Genesis and checkpoint states
    /// outside it are kept to rebuild others, not to extend: a branch growing from one of them
    /// waits in the bounded deferred buffer until it outweighs the tip, like a branch from an
    /// archived state. Otherwise blocks forking from genesis at the lowest difficulty would each
    /// be validated and kept for good.
    pub fn live_state(&self, hash: &Hash) -> Option<&ConsensusState> {
        let window_start = self.tip().height.saturating_sub(self.state_window);
        self.states
            .get(hash)
            .filter(|state| state.height >= window_start)
    }

    /// What needs no state. After this the hash pins the whole body, so the copy kept is the only
    /// one there is, and a block that fails later will fail for everyone. A block ahead of the
    /// clock stops here, before it can be remembered as invalid.
    fn check_deferrable(&self, block: &HeartbeatBlock, now: u64) -> Result<()> {
        let header = &block.header;
        let parent = header
            .parent
            .and_then(|hash| self.known_header(&hash))
            .ok_or(ConsensusError::Invalid("unknown block parent"))?;
        if header.protocol_version != PROTOCOL_VERSION || header.network != chain_params().id {
            return Err(ConsensusError::Invalid("wrong protocol or network"));
        }
        if header.height != next_height(parent.height)? {
            return Err(ConsensusError::Invalid("block is not a direct child"));
        }
        if header.timestamp > now.saturating_add(MAX_FUTURE_TIME_SECS) {
            return Err(ConsensusError::Invalid(
                "timestamp outside consensus bounds",
            ));
        }
        check_body_commitments(block)
    }

    fn defer_block(&mut self, block: HeartbeatBlock) -> Result<bool> {
        let hash = block.hash();
        let parent = block
            .header
            .parent
            .ok_or(ConsensusError::Invalid("cannot submit a second genesis"))?;
        let parent_work = self
            .deferred
            .get(&parent)
            .map(|parent| &parent.chainwork)
            .or_else(|| self.chainwork.get(&parent))
            .ok_or(ConsensusError::Invalid("unknown block parent"))?;
        let chainwork = parent_work + block_work(&block.header.target)?;
        let heavier = chainwork > self.tip().chainwork;
        self.deferred_bytes += deferred_size(&block);
        self.deferred
            .insert(hash, DeferredBlock { block, chainwork });
        if heavier {
            return self.activate_deferred(hash);
        }
        if self.deferred_bytes > MAX_DEFERRED_BYTES {
            // An honest branch comes back through sync; a flood has nothing left to build on.
            self.deferred.clear();
            self.deferred_bytes = 0;
        }
        Ok(false)
    }

    fn activate_deferred(&mut self, tip: Hash) -> Result<bool> {
        let mut branch = Vec::new();
        let mut cursor = Some(tip);
        while let Some(deferred) = cursor.and_then(|hash| self.deferred.remove(&hash)) {
            self.deferred_bytes -= deferred_size(&deferred.block);
            cursor = deferred.block.header.parent;
            branch.push(deferred.block);
        }
        let branch_tip = branch.first().map_or(0, |block| block.header.height);
        let mut activated = false;
        for block in branch.into_iter().rev() {
            let hash = block.hash();
            // The clock was checked on arrival. Looking again would let a step back in time count
            // as invalid, which `rejected` would then remember.
            match self.index_block(block, u64::MAX) {
                Ok(true) => activated = true,
                // Without this a deep branch would hold every full state until it activates. The
                // window follows the branch, which may be about to become the tip.
                Ok(false) => self.prune_states(self.tip().height.min(branch_tip), &hash),
                Err(error) => {
                    self.remember_rejected(hash);
                    // Whatever else waits here may build on the block that just failed.
                    self.deferred.clear();
                    self.deferred_bytes = 0;
                    // An activated block must still reach the repository.
                    return if activated { Ok(true) } else { Err(error) };
                }
            }
        }
        Ok(activated)
    }

    fn remember_rejected(&mut self, hash: Hash) {
        if self.rejected.len() == MAX_REJECTED_BLOCKS {
            self.rejected.clear();
        }
        self.rejected.insert(hash);
    }

    fn index_block(&mut self, block: HeartbeatBlock, now: u64) -> Result<bool> {
        let hash = block.hash();
        let parent_hash = block
            .header
            .parent
            .ok_or(ConsensusError::Invalid("cannot submit a second genesis"))?;
        let parent = self
            .state(&parent_hash)
            .ok_or(ConsensusError::Invalid("unknown block parent"))?;
        let state = apply_block(&parent, &block, now)?;
        drop(parent);
        let previous = self.tip();
        let activates = state.chainwork > previous.chainwork;
        let lowest_tip = previous.height.min(state.height);
        self.blocks.insert(hash, block);
        self.chainwork.insert(hash, state.chainwork.clone());
        self.states.insert(hash, state);
        if activates {
            self.active_tip = hash;
            self.prune_states(lowest_tip, &hash);
        }
        Ok(activates)
    }

    fn known_header(&self, hash: &Hash) -> Option<&HeartbeatHeader> {
        self.blocks
            .get(hash)
            .or_else(|| self.deferred.get(hash).map(|deferred| &deferred.block))
            .map(|block| &block.header)
    }

    fn child_target(&self, parent_hash: &Hash) -> Result<Hash> {
        let parent = self
            .known_header(parent_hash)
            .ok_or(ConsensusError::Invalid("unknown block parent"))?;
        let previous = parent
            .parent
            .and_then(|hash| self.known_header(&hash))
            .map(|header| header.timestamp);
        next_target(&parent.target, previous, parent.timestamp)
    }

    /// Blocks on `tip`'s branch that the active chain does not contain, oldest first. Called with
    /// the previous tip after a reorg, these are the disconnected blocks.
    pub fn blocks_off_active_chain(&self, tip: &Hash) -> Vec<&HeartbeatBlock> {
        let mut off_chain = Vec::new();
        let (mut branch, mut active) = (self.blocks.get(tip), self.blocks.get(&self.active_tip));
        while let (Some(left), Some(right)) = (branch, active) {
            if left.hash() == right.hash() {
                break;
            }
            if left.header.height >= right.header.height {
                off_chain.push(left);
                branch = left
                    .header
                    .parent
                    .and_then(|parent| self.blocks.get(&parent));
            }
            if right.header.height >= left.header.height {
                active = right
                    .header
                    .parent
                    .and_then(|parent| self.blocks.get(&parent));
            }
        }
        off_chain.reverse();
        off_chain
    }

    /// `lowest_tip` covers both the new and the previous tip, so `rollback_submission` keeps its
    /// state and `tip` always finds the active one. `newest` is the next block's parent.
    fn prune_states(&mut self, lowest_tip: u64, newest: &Hash) {
        let window_start = lowest_tip.saturating_sub(self.state_window);
        let tip = lowest_tip.max(self.replay_height);
        let interval = self.state_checkpoint_interval;
        let archive = self.archive.as_deref();
        let mut archived = false;
        self.states.retain(|hash, state| {
            if hash == newest || state.height >= window_start || state.height == 0 {
                return true;
            }
            if !checkpoint_kept(state.height, tip, interval) {
                return false;
            }
            let Some(archive) = archive else {
                return true;
            };
            archive.put(state);
            archived = true;
            false
        });
        if let Some(archive) = archive.filter(|_| archived) {
            archive.retain(&|height| checkpoint_kept(height, tip, interval));
        }
    }

    /// Undo a block that was just indexed when durable publication of its active tip failed.
    ///
    /// The application calls this only for a newly activated block. Keeping the rollback local
    /// avoids cloning every historical block and post-state before each submission.
    pub(crate) fn rollback_submission(&mut self, hash: Hash, previous_tip: Hash) {
        self.blocks.remove(&hash);
        self.states.remove(&hash);
        self.chainwork.remove(&hash);
        self.active_tip = previous_tip;
    }

    pub fn canonical_block_at_height(&self, height: u64) -> Option<&HeartbeatBlock> {
        let mut cursor = self.active_tip;
        loop {
            let block = self.blocks.get(&cursor)?;
            match block.header.height.cmp(&height) {
                std::cmp::Ordering::Equal => return Some(block),
                std::cmp::Ordering::Less => return None,
                std::cmp::Ordering::Greater => cursor = block.header.parent?,
            }
        }
    }

    /// Return only the canonical suffix above `height`, in ascending order.
    pub fn canonical_blocks_after(&self, height: Option<u64>) -> Vec<&HeartbeatBlock> {
        let mut blocks = Vec::new();
        let mut cursor = self.active_tip;
        loop {
            let block = self
                .blocks
                .get(&cursor)
                .expect("canonical block is indexed");
            if height.is_some_and(|height| block.header.height <= height) {
                break;
            }
            blocks.push(block);
            let Some(parent) = block.header.parent else {
                break;
            };
            cursor = parent;
        }
        blocks.reverse();
        blocks
    }

    pub fn canonical_blocks(&self) -> Vec<&HeartbeatBlock> {
        self.canonical_blocks_after(None)
    }
}

fn deferred_size(block: &HeartbeatBlock) -> usize {
    block.canonical_size()
        + block
            .sidecar
            .as_ref()
            .map_or(0, |sidecar| sidecar.canonical_size())
}

impl ConsensusState {
    pub fn state_root(&self) -> Hash {
        let mut out = Vec::new();
        put_u64(&mut out, self.height);
        put_u64(&mut out, self.minted);
        put_u64(&mut out, self.ledger_blocks);
        // Tip hashes, timestamps, chainwork and the current Ledger anchor are derived chain indexes.
        // They are deliberately not part of the UTXO state commitment: an included sidecar's
        // next anchor is the hash of the header that contains this root, so committing that anchor
        // here would create a hash cycle.
        put_u32(&mut out, self.utxos.len() as u32);
        for (point, output) in &self.utxos {
            put_outpoint(&mut out, point);
            put_output(&mut out, output);
        }
        put_u32(&mut out, self.tickets.len() as u32);
        for ticket in self.tickets.values() {
            out.extend_from_slice(&ticket.id);
            put_u64(&mut out, ticket.included_height);
            put_u64(&mut out, ticket.budget);
            put_u64(&mut out, ticket.duration);
            out.extend_from_slice(&ticket.mining_public_key);
            out.extend_from_slice(&ticket.lottery_seed);
        }
        tagged_hash(b"IUNA-STATE-v1", &out)
    }

    pub fn monetary_total(&self) -> Result<Amount> {
        let mut total = 0u64;
        for output in self.utxos.values() {
            total = checked_add(total, output.value)?;
        }
        for ticket in self.tickets.values() {
            let processed = self
                .height
                .checked_sub(ticket.included_height)
                .and_then(|offset| offset.checked_add(1))
                .ok_or(ConsensusError::Arithmetic)?;
            total = checked_add(total, ticket.remaining_after(processed)?)?;
        }
        Ok(total)
    }

    pub fn median_time_past(&self) -> Result<u64> {
        let mut timestamps = self.recent_timestamps.clone();
        timestamps.sort_unstable();
        timestamps
            .get(timestamps.len() / 2)
            .copied()
            .ok_or(ConsensusError::Invalid("missing median-time-past context"))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Winner {
    pub ticket_id: Hash,
    pub slot: u64,
    pub output: Hash,
    pub weight: Amount,
    pub heartbeat: Hash,
    pub heartbeat_height: u64,
    pub parent_anchor: Hash,
    pub mining_public_key: PublicKey,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InclusionWinners {
    /// The exact deadline winner that the next heartbeat must include, when present.
    pub required: Option<Winner>,
    /// Every winner whose three-heartbeat inclusion window is still open.
    pub available: Vec<Winner>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PayoutBreakdown {
    pub subsidy: Amount,
    pub winner_fees: Amount,
    pub heartbeat_fees: Amount,
    pub inclusion_fees: Amount,
    pub expenditure: Amount,
}

impl PayoutBreakdown {
    pub fn heartbeat_total(&self) -> Result<Amount> {
        checked_add(
            checked_add(self.heartbeat_fees, self.inclusion_fees)?,
            self.expenditure,
        )
    }

    fn canonical(&self) -> Vec<u8> {
        let mut out = Vec::new();
        put_u64(&mut out, self.subsidy);
        put_u64(&mut out, self.winner_fees);
        put_u64(&mut out, self.heartbeat_fees);
        put_u64(&mut out, self.inclusion_fees);
        put_u64(&mut out, self.expenditure);
        out
    }
}

/// Replays the deterministic transition for an already-known block and returns the exact payout
/// amounts committed by its header. Adapters use this instead of duplicating reward arithmetic.
pub fn block_payouts(parent: &ConsensusState, block: &HeartbeatBlock) -> Result<PayoutBreakdown> {
    transition(parent, block).map(|(_, payouts)| payouts)
}

pub fn subsidy(ledger_blocks_before: u64, minted: Amount) -> Result<Amount> {
    if minted > MAX_MONEY {
        return Err(ConsensusError::Invalid("minted supply exceeds MAX_MONEY"));
    }
    let remaining = MAX_MONEY - minted;
    if remaining == 0 {
        return Ok(0);
    }
    let era = ledger_blocks_before / LEDGER_HALVING_INTERVAL;
    let scheduled = if era < 33 {
        INITIAL_LEDGER_SUBSIDY >> era
    } else {
        0
    };
    Ok(if scheduled == 0 {
        remaining
    } else {
        scheduled.min(remaining)
    })
}

pub fn minimum_ticket_budget(duration: u64, next_reward: Amount) -> Result<Amount> {
    if !(1..=MAX_TICKET_DURATION).contains(&duration) {
        return Err(ConsensusError::Invalid("ticket duration out of range"));
    }
    let numerator = checked_mul(next_reward, duration + 9)?;
    let denominator = LEDGER_TARGET_INTERVAL_HEARTBEATS
        .checked_mul(MAX_TRACKED_TICKETS as u64)
        .ok_or(ConsensusError::Arithmetic)?;
    let capacity_price = numerator
        .checked_add(denominator - 1)
        .ok_or(ConsensusError::Arithmetic)?
        / denominator;
    Ok(MIN_TICKET_BUDGET.max(capacity_price))
}

pub fn lottery_winners(state: &ConsensusState, heartbeat: &Heartbeat) -> Result<Vec<Winner>> {
    let active = state
        .tickets
        .values()
        .filter_map(|ticket| {
            ticket
                .weight_at(heartbeat.height)
                .map(|weight| (ticket, weight))
        })
        .collect::<Vec<_>>();
    let total_weight = active
        .iter()
        .try_fold(0u64, |sum, (_, weight)| checked_add(sum, *weight))?;
    if total_weight > MAX_MONEY {
        return Err(ConsensusError::Invalid(
            "active lottery weight exceeds MAX_MONEY",
        ));
    }
    if total_weight == 0 {
        return Ok(Vec::new());
    }
    let denominator =
        BigUint::from(LEDGER_TARGET_INTERVAL_HEARTBEATS) * BigUint::from(total_weight);
    let two_256 = BigUint::one() << 256usize;
    let mut winners = Vec::new();
    for (ticket, weight) in active {
        let slot = ticket
            .slot_at(heartbeat.height)
            .ok_or(ConsensusError::Invalid("active ticket is missing its slot"))?;
        let mut lottery_preimage = Vec::new();
        lottery_preimage.extend_from_slice(&heartbeat.hash);
        lottery_preimage.extend_from_slice(&heartbeat.parent_anchor);
        lottery_preimage.extend_from_slice(&ticket.id);
        put_u64(&mut lottery_preimage, slot);
        lottery_preimage.extend_from_slice(&ticket.lottery_seed);
        let output = tagged_hash(b"IUNA-LEDGER-LOT-v1", &lottery_preimage);
        let threshold = (&two_256 * BigUint::from(weight)) / &denominator;
        if BigUint::from_bytes_be(&output) < threshold {
            winners.push(Winner {
                ticket_id: ticket.id,
                slot,
                output,
                weight,
                heartbeat: heartbeat.hash,
                heartbeat_height: heartbeat.height,
                parent_anchor: heartbeat.parent_anchor,
                mining_public_key: ticket.mining_public_key,
            });
        }
    }
    Ok(winners)
}

pub fn inclusion_winners(
    parent: &ConsensusState,
    inclusion_height: u64,
) -> Result<InclusionWinners> {
    if inclusion_height != next_height(parent.height)? {
        return Err(ConsensusError::Invalid(
            "winner selection requested for non-child height",
        ));
    }
    let mut available = Vec::new();
    for heartbeat in &parent.heartbeats {
        if heartbeat.height >= inclusion_height
            || heartbeat.height.saturating_add(WINNER_WINDOW) < inclusion_height
            || heartbeat.parent_anchor != parent.ledger_parent_anchor
        {
            continue;
        }
        available.extend(lottery_winners(parent, heartbeat)?);
    }
    let deadline_height = inclusion_height.saturating_sub(WINNER_WINDOW);
    let required = available
        .iter()
        .filter(|winner| winner.heartbeat_height == deadline_height)
        .min_by(|left, right| compare_winners(left, right))
        .cloned();
    available.sort_by(|left, right| {
        left.heartbeat_height
            .cmp(&right.heartbeat_height)
            .then_with(|| compare_winners(left, right))
    });
    Ok(InclusionWinners {
        required,
        available,
    })
}

/// Validates a signed, non-empty Ledger candidate for one of the winners that may be included in
/// the next Heartbeat. Deadline fallbacks are constructed by Heartbeat miners and therefore do
/// not enter the candidate pool.
pub fn validate_pending_candidate(state: &ConsensusState, sidecar: &Sidecar) -> Result<Amount> {
    validate_pending_candidate_with(state, sidecar, || {
        inclusion_winners(state, next_height(state.height)?)
    })
}

/// Like [`validate_pending_candidate`], with the next block's winners from `selection`, which a
/// caller can cache per tip. The checks that need no winners come first: a candidate that no
/// tracked ticket's mining key signed costs a lookup and one signature check, never the lottery
/// over every ticket or the hashes of its transactions.
pub fn validate_pending_candidate_with<S: std::borrow::Borrow<InclusionWinners>>(
    state: &ConsensusState,
    sidecar: &Sidecar,
    selection: impl FnOnce() -> Result<S>,
) -> Result<Amount> {
    if sidecar.transactions.is_empty() {
        return Err(ConsensusError::Invalid(
            "signed Ledger candidate must contain transactions",
        ));
    }
    if sidecar.header.version != PROTOCOL_VERSION
        || sidecar.header.parent_anchor != state.ledger_parent_anchor
    {
        return Err(ConsensusError::Invalid("invalid candidate header"));
    }
    // `lottery_winners` copies each winner's mining key from its tracked ticket, so this lookup
    // checks the same key the winner would; the two must stay in step.
    let ticket = state
        .tickets
        .get(&sidecar.header.ticket_id)
        .ok_or(ConsensusError::Invalid(
            "candidate does not reference an eligible winner",
        ))?;
    verify_signature(
        &ticket.mining_public_key,
        &sidecar.header.signing_digest(),
        &sidecar.header.signature,
    )?;
    let selection = selection()?;
    let selection = selection.borrow();
    if selection.required.is_some() {
        return Err(ConsensusError::Invalid(
            "deadline accepts only the canonical empty fallback",
        ));
    }
    check_sidecar_commitments(sidecar)?;
    eligible_sidecar_winner(state, sidecar, selection.available.iter().cloned())?;
    check_pending_ledger_batch(state, &sidecar.transactions, sidecar.header.lottery_height)
}

pub fn validate_pending_transaction(
    state: &ConsensusState,
    transaction: &Transaction,
) -> Result<Amount> {
    validate_pending_transactions(state, std::slice::from_ref(transaction))
}

/// Checks pending transactions against the tip's height as Ledger reference height: the highest
/// `lottery_height` a candidate in the next block can have. A candidate for an older lottery uses
/// [`validate_pending_transactions_at`] with its own height.
pub fn validate_pending_transactions(
    state: &ConsensusState,
    transactions: &[Transaction],
) -> Result<Amount> {
    check_pending_ledger_batch(state, transactions, state.height)
}

/// Like [`validate_pending_transactions`], for a candidate whose `lottery_height` is
/// `reference_height`.
pub fn validate_pending_transactions_at(
    state: &ConsensusState,
    transactions: &[Transaction],
    reference_height: u64,
) -> Result<Amount> {
    check_pending_ledger_batch(state, transactions, reference_height)
}

/// The transaction version every candidate in the block after `state` accepts: version 4 once
/// even the oldest lottery that block can still include has reached the activation height.
/// Wallets build this version, so a payment never waits for a newer lottery.
pub fn next_block_transaction_version(state: &ConsensusState) -> u16 {
    let oldest_lottery = state.height.saturating_sub(WINNER_WINDOW - 1);
    if oldest_lottery >= chain_params().transaction_v4_height {
        TRANSACTION_VERSION
    } else {
        PROTOCOL_VERSION
    }
}

/// Gives the result of applying the batch to `state` without copying any of it, so a relayed
/// object that spends unknown outputs costs a few lookups instead of a copy of the chain state.
fn check_pending_ledger_batch(
    state: &ConsensusState,
    transactions: &[Transaction],
    reference_height: u64,
) -> Result<Amount> {
    let batch = check_ledger_batch(&state.utxos, transactions, reference_height)?;
    ensure_new_outputs(
        &state.utxos,
        &batch.spent,
        batch.created.iter().map(|(point, _)| point),
        "duplicate transaction output ID",
    )?;
    Ok(batch.fees)
}

pub fn validate_pending_ticket(
    state: &ConsensusState,
    ticket: &TicketTransaction,
) -> Result<Amount> {
    validate_pending_tickets(state, std::slice::from_ref(ticket))
}

pub fn validate_pending_tickets(
    state: &ConsensusState,
    tickets: &[TicketTransaction],
) -> Result<Amount> {
    let height = state
        .height
        .checked_add(1)
        .ok_or(ConsensusError::Arithmetic)?;
    let batch = check_ticket_batch(state, height, tickets)?;
    ensure_new_outputs(
        &state.utxos,
        &batch.spent,
        batch.changes.iter().map(|(point, _)| point),
        "duplicate ticket change ID",
    )?;
    let mut records = BTreeSet::new();
    if batch
        .records
        .iter()
        .any(|record| !records.insert(record.id) || state.tickets.contains_key(&record.id))
    {
        return Err(ConsensusError::Invalid("duplicate tracked ticket ID"));
    }
    Ok(batch.fees)
}

/// Heartbeats over which a ticket of `duration` slots pays out its budget, inclusion block first.
pub fn ticket_lifecycle_length(duration: u64) -> u64 {
    duration + 9
}

/// Splits a sidecar's summed fees into the Heartbeat miner's and the Ledger winner's share. The
/// split applies to the block total, so an odd unit goes to the winner once per block.
pub fn split_transaction_fees(total: Amount) -> (Amount, Amount) {
    let heartbeat = total / 2;
    (heartbeat, total - heartbeat)
}

/// The winner `block`'s sidecar settles to, if it has one.
pub fn sidecar_winner(parent: &ConsensusState, block: &HeartbeatBlock) -> Result<Option<Winner>> {
    validate_sidecar_selection(parent, block)
}

/// How many new tickets a child of `state` can add before `transition` rejects it for exceeding
/// `MAX_TRACKED_TICKETS`. Template selection must respect this, or assembly fails outright.
pub fn tracked_ticket_capacity(state: &ConsensusState) -> Result<usize> {
    let height = next_height(state.height)?;
    let mut retained = 0usize;
    for ticket in state.tickets.values() {
        let offset = height
            .checked_sub(ticket.included_height)
            .ok_or(ConsensusError::Arithmetic)?;
        if offset.checked_add(1).ok_or(ConsensusError::Arithmetic)? != ticket.lifecycle_length() {
            retained += 1;
        }
    }
    Ok(MAX_TRACKED_TICKETS.saturating_sub(retained))
}

/// Inclusion fee of `ticket` against `utxos`, or `None` if an input is missing or the inputs do
/// not cover budget and change.
pub fn ticket_fee(
    utxos: &BTreeMap<OutPoint, Output>,
    ticket: &TicketTransaction,
) -> Option<Amount> {
    let inputs = ticket.inputs.iter().try_fold(0u64, |total, input| {
        total.checked_add(utxos.get(&input.previous_output)?.value)
    })?;
    let change = ticket.change.as_ref().map_or(0, |output| output.value);
    inputs.checked_sub(change)?.checked_sub(ticket.budget)
}

/// The state `block`'s tickets are validated against: its parent plus the sidecar transactions
/// and settlement outputs. Ticket inputs may spend outputs created at that stage of the block.
pub fn ticket_input_state(
    parent: &ConsensusState,
    block: &HeartbeatBlock,
) -> Result<ConsensusState> {
    apply_ledger_stage(parent, block).map(|(state, _)| state)
}

pub fn expected_target(state: &ConsensusState, candidate_height: u64) -> Result<Hash> {
    if candidate_height != next_height(state.height)? {
        return Err(ConsensusError::Invalid(
            "target requested for non-child height",
        ));
    }
    let [.., tip] = state.recent_timestamps[..] else {
        return Err(ConsensusError::Invalid("missing target context"));
    };
    let previous = state.recent_timestamps.iter().rev().nth(1).copied();
    next_target(&state.tip_target, previous, tip)
}

/// The target of a child of the block with `tip_target` and timestamp `tip`, whose own parent has
/// timestamp `previous`.
fn next_target(tip_target: &Hash, previous: Option<u64>, tip: u64) -> Result<Hash> {
    // Relative ASERT: each child scales its parent's target by 2^((solvetime - 60) / half-life).
    // Without clamping this telescopes to absolute ASERT, but it carries no schedule debt from an
    // old genesis timestamp, so a network that was idle for days does not burst-mine to catch up.
    // 16 fractional bits and the BCH integer polynomial keep implementations bit-for-bit
    // deterministic. The child header commits a target derived solely from parent context; its
    // own timestamp first influences the following block, so miners cannot choose their target.
    let Some(previous) = previous else {
        // Block 1 has no parent solvetime and keeps the genesis target.
        return Ok(*tip_target);
    };
    let solvetime = i128::from(tip) - i128::from(previous);
    let drift = solvetime - i128::from(HEARTBEAT_TARGET_INTERVAL_SECS);
    // Round to nearest: always flooring would bias every step harder and drift the mean
    // Heartbeat interval above 60 seconds.
    let half_life = i128::from(ASERT_HALF_LIFE_SECS);
    let exponent = (drift * 65_536 + half_life / 2).div_euclid(half_life);
    let shifts = exponent.div_euclid(65_536);
    let fraction = exponent.rem_euclid(65_536) as u128;
    let fraction_squared = fraction * fraction;
    let fraction_cubed = fraction_squared * fraction;
    let factor = 65_536u128
        + ((195_766_423_245_049u128 * fraction
            + 971_821_376u128 * fraction_squared
            + 5_127u128 * fraction_cubed
            + (1u128 << 47))
            >> 48);
    let mut target = BigUint::from_bytes_be(tip_target) * BigUint::from(factor);
    // A 256-bit shift already passes MAX_TARGET, so this changes no result, only the allocation
    // that an unvalidated deferred timestamp could otherwise ask for.
    let shifts = shifts.min(256);
    if shifts < 0 {
        target >>= usize::try_from(-shifts).map_err(|_| ConsensusError::Arithmetic)?;
    } else {
        target <<= usize::try_from(shifts).map_err(|_| ConsensusError::Arithmetic)?;
    }
    target >>= 16usize;
    let maximum = BigUint::from_bytes_be(&MAX_TARGET);
    if target > maximum {
        target = maximum;
    }
    if target.is_zero() {
        target = BigUint::one();
    }
    biguint_hash(&target)
}

pub fn block_work(target: &Hash) -> Result<BigUint> {
    let target = BigUint::from_bytes_be(target);
    let maximum = (BigUint::one() << 256usize) - BigUint::one();
    if target.is_zero() || target > maximum {
        return Err(ConsensusError::Invalid("target out of range"));
    }
    Ok((&maximum / (target + BigUint::one())) + BigUint::one())
}

/// Construct and validate the special height-zero block.  The caller mines the returned header
/// by varying its nonce and then calls this function once more with that nonce.
pub fn validate_genesis(block: &HeartbeatBlock, now: u64) -> Result<ConsensusState> {
    validate_genesis_for(chain_params(), block, now)
}

fn validate_genesis_for(
    params: &ChainParams,
    block: &HeartbeatBlock,
    now: u64,
) -> Result<ConsensusState> {
    if block.header.protocol_version != PROTOCOL_VERSION
        || block.header.network != params.id
        || block.header.height != 0
        || block.header.parent.is_some()
        || block.header.timestamp != params.genesis_timestamp
        || block.header.miner_public_key != GENESIS_MINER
        || block.header.target != MAX_TARGET
        || block.header.timestamp > now.saturating_add(MAX_FUTURE_TIME_SECS)
        || !block.tickets.is_empty()
        || block.sidecar.is_some()
        || check_header_encoding(&block.header).is_err()
    {
        return Err(ConsensusError::Invalid("invalid genesis fields"));
    }
    if block.header.tickets_root != merkle_root(&[]) || block.header.candidate_hash.is_some() {
        return Err(ConsensusError::Invalid("invalid genesis commitments"));
    }
    let genesis_outpoint = OutPoint {
        transaction_id: tagged_hash(b"IUNA-GENESIS-PAYOUT-v1", &block.header.miner_public_key),
        output_index: 0,
    };
    let mut state = ConsensusState {
        height: 0,
        tip: ZERO_HASH,
        tip_timestamp: block.header.timestamp,
        tip_target: block.header.target,
        genesis_timestamp: block.header.timestamp,
        utxos: BTreeMap::from([(
            genesis_outpoint,
            Output {
                owner: address_from_public_key(&block.header.miner_public_key),
                value: GENESIS_REWARD,
            },
        )]),
        tickets: BTreeMap::new(),
        heartbeats: Vec::new(),
        ledger_parent_anchor: LEDGER_GENESIS_ANCHOR,
        ledger_blocks: 0,
        minted: GENESIS_REWARD,
        chainwork: block_work(&block.header.target)?,
        recent_timestamps: vec![block.header.timestamp],
    };
    if block.header.payout_commitment
        != tagged_hash(b"IUNA-HEARTBEAT-PAYOUT-v1", &GENESIS_REWARD.to_be_bytes())
    {
        return Err(ConsensusError::Invalid("invalid genesis payout commitment"));
    }
    // The tip is excluded while constructing the post-state to avoid a hash cycle.
    if block.header.post_state_root != state.state_root() {
        return Err(ConsensusError::Invalid("invalid genesis state root"));
    }
    let hash = block.hash();
    if hash != params.genesis_hash {
        return Err(ConsensusError::Invalid(
            "genesis hash does not identify this network",
        ));
    }
    if BigUint::from_bytes_be(&hash) > BigUint::from_bytes_be(&block.header.target) {
        return Err(ConsensusError::Invalid(
            "genesis proof of work does not meet target",
        ));
    }
    state.tip = hash;
    state.heartbeats.push(Heartbeat {
        height: 0,
        hash,
        parent_anchor: LEDGER_GENESIS_ANCHOR,
    });
    Ok(state)
}

fn genesis_template(params: &ChainParams) -> Result<HeartbeatBlock> {
    let timestamp = params.genesis_timestamp;
    let miner_public_key = GENESIS_MINER;
    let payout_commitment = tagged_hash(b"IUNA-HEARTBEAT-PAYOUT-v1", &GENESIS_REWARD.to_be_bytes());
    let mut block = HeartbeatBlock {
        header: HeartbeatHeader {
            protocol_version: PROTOCOL_VERSION,
            network: params.id.to_owned(),
            height: 0,
            parent: None,
            timestamp,
            target: MAX_TARGET,
            nonce: 0,
            miner_public_key,
            tickets_root: merkle_root(&[]),
            candidate_hash: None,
            post_state_root: ZERO_HASH,
            payout_commitment,
            ..HeartbeatHeader::default()
        },
        tickets: Vec::new(),
        sidecar: None,
    };
    let genesis_outpoint = OutPoint {
        transaction_id: tagged_hash(b"IUNA-GENESIS-PAYOUT-v1", &miner_public_key),
        output_index: 0,
    };
    let state = ConsensusState {
        height: 0,
        tip: ZERO_HASH,
        tip_timestamp: timestamp,
        tip_target: MAX_TARGET,
        genesis_timestamp: timestamp,
        utxos: BTreeMap::from([(
            genesis_outpoint,
            Output {
                owner: address_from_public_key(&miner_public_key),
                value: GENESIS_REWARD,
            },
        )]),
        tickets: BTreeMap::new(),
        heartbeats: Vec::new(),
        ledger_parent_anchor: LEDGER_GENESIS_ANCHOR,
        ledger_blocks: 0,
        minted: GENESIS_REWARD,
        chainwork: block_work(&MAX_TARGET)?,
        recent_timestamps: vec![timestamp],
    };
    block.header.post_state_root = state.state_root();
    Ok(block)
}

pub fn pinned_genesis() -> Result<(HeartbeatBlock, ConsensusState)> {
    pinned_genesis_for(chain_params())
}

pub fn pinned_genesis_for(params: &ChainParams) -> Result<(HeartbeatBlock, ConsensusState)> {
    let mut block = genesis_template(params)?;
    block.header.nonce = params.genesis_nonce;
    let state = validate_genesis_for(params, &block, params.genesis_timestamp)?;
    Ok((block, state))
}

/// Search the genesis nonce from scratch. Only needed to re-pin a network's
/// [`ChainParams::genesis_nonce`] and [`ChainParams::genesis_hash`] after a parameter change.
pub fn search_genesis_nonce(params: &ChainParams, workers: usize) -> Result<(u64, Hash)> {
    let mut block = genesis_template(params)?;
    if !mine_nonce_with_workers(
        &mut block.header,
        workers.max(1),
        &AtomicBool::new(false),
        None,
    )? {
        return Err(ConsensusError::Arithmetic);
    }
    Ok((block.header.nonce, block.hash()))
}

/// The one check that needs no chain state, so it can reject junk before anything expensive runs.
/// Hashes are big-endian, so comparing bytes compares values.
pub fn check_proof_of_work(header: &HeartbeatHeader) -> Result<()> {
    check_header_encoding(header)?;
    if header.target > MAX_TARGET || header.hash() > header.target {
        return Err(ConsensusError::Invalid(
            "proof of work does not meet target",
        ));
    }
    Ok(())
}

/// Whether `header` is a child of `parent` with the target consensus demands. Together with
/// `check_proof_of_work` this makes a header cost real work at the chain's current difficulty.
pub fn check_child_header(parent: &ConsensusState, header: &HeartbeatHeader) -> Result<()> {
    if header.height != next_height(parent.height)? || header.parent != Some(parent.tip) {
        return Err(ConsensusError::Invalid("block is not a direct child"));
    }
    if header.target != expected_target(parent, header.height)? {
        return Err(ConsensusError::Invalid("incorrect ASERT target"));
    }
    Ok(())
}

pub fn apply_block(
    parent: &ConsensusState,
    block: &HeartbeatBlock,
    now: u64,
) -> Result<ConsensusState> {
    check_proof_of_work(&block.header)?;
    validate_header_shell(parent, block, now)?;
    let (mut state, payouts) = transition(parent, block)?;
    if block.header.payout_commitment != tagged_hash(b"IUNA-PAYOUTS-v1", &payouts.canonical()) {
        return Err(ConsensusError::Invalid("invalid payout commitment"));
    }
    if block.header.post_state_root != state.state_root() {
        return Err(ConsensusError::Invalid("invalid post-state root"));
    }
    let hash = block.hash();
    state.tip = hash;
    if block.sidecar.is_some() {
        state.ledger_parent_anchor = hash;
    }
    state.heartbeats.push(Heartbeat {
        height: block.header.height,
        hash,
        parent_anchor: state.ledger_parent_anchor,
    });
    state
        .heartbeats
        .retain(|heartbeat| heartbeat.height.saturating_add(WINNER_WINDOW) >= block.header.height);
    Ok(state)
}

/// Build all deterministic commitments and search the PoW nonce.  Production miners can
/// use the same commitments with a parallel nonce search; this helper is also the canonical test
/// fixture builder.
pub fn mine_child(
    parent: &ConsensusState,
    timestamp: u64,
    miner_public_key: PublicKey,
    tickets: Vec<TicketTransaction>,
    sidecar: Option<Sidecar>,
) -> Result<(HeartbeatBlock, ConsensusState)> {
    mine_child_with_workers(parent, timestamp, miner_public_key, tickets, sidecar, 1)
}

pub fn mine_child_with_workers(
    parent: &ConsensusState,
    timestamp: u64,
    miner_public_key: PublicKey,
    tickets: Vec<TicketTransaction>,
    sidecar: Option<Sidecar>,
    workers: usize,
) -> Result<(HeartbeatBlock, ConsensusState)> {
    let never = AtomicBool::new(false);
    mine_child_until(
        parent,
        timestamp,
        miner_public_key,
        tickets,
        sidecar,
        workers,
        &never,
    )?
    .ok_or(ConsensusError::Arithmetic)
}

/// Like [`mine_child_with_workers`], but returns `Ok(None)` as soon as `stop` is set, so a
/// miner can abandon stale work when a peer extends the tip or the template should be refreshed.
pub fn mine_child_until(
    parent: &ConsensusState,
    timestamp: u64,
    miner_public_key: PublicKey,
    tickets: Vec<TicketTransaction>,
    sidecar: Option<Sidecar>,
    workers: usize,
    stop: &AtomicBool,
) -> Result<Option<(HeartbeatBlock, ConsensusState)>> {
    mine_child_until_with_counter(
        parent,
        timestamp,
        miner_public_key,
        tickets,
        sidecar,
        workers,
        stop,
        None,
    )
}

/// Like [`mine_child_until`], while adding every attempted nonce to `hashes`. The counter is
/// observational only and cannot affect block construction or consensus validation.
#[allow(clippy::too_many_arguments)]
pub fn mine_child_until_counted(
    parent: &ConsensusState,
    timestamp: u64,
    miner_public_key: PublicKey,
    tickets: Vec<TicketTransaction>,
    sidecar: Option<Sidecar>,
    workers: usize,
    stop: &AtomicBool,
    hashes: &AtomicU64,
) -> Result<Option<(HeartbeatBlock, ConsensusState)>> {
    mine_child_until_with_counter(
        parent,
        timestamp,
        miner_public_key,
        tickets,
        sidecar,
        workers,
        stop,
        Some(hashes),
    )
}

/// A child of `parent` with every commitment filled in and nonce, extranonce and the rolled
/// version bits still to search. A Stratum pool hands this out as work; the CPU miner searches it
/// itself.
pub fn child_template(
    parent: &ConsensusState,
    timestamp: u64,
    miner_public_key: PublicKey,
    reward_split: Vec<RewardShare>,
    tickets: Vec<TicketTransaction>,
    sidecar: Option<Sidecar>,
) -> Result<HeartbeatBlock> {
    child_template_with_payouts(
        parent,
        timestamp,
        miner_public_key,
        reward_split,
        tickets,
        sidecar,
    )
    .map(|(block, _)| block)
}

/// [`child_template`], with the payouts its header commits to.
pub fn child_template_with_payouts(
    parent: &ConsensusState,
    timestamp: u64,
    miner_public_key: PublicKey,
    reward_split: Vec<RewardShare>,
    tickets: Vec<TicketTransaction>,
    sidecar: Option<Sidecar>,
) -> Result<(HeartbeatBlock, PayoutBreakdown)> {
    let height = next_height(parent.height)?;
    let ticket_ids = tickets
        .iter()
        .map(TicketTransaction::id)
        .collect::<Vec<_>>();
    let mut block = HeartbeatBlock {
        header: HeartbeatHeader {
            protocol_version: PROTOCOL_VERSION,
            network: chain_params().id.to_owned(),
            height,
            parent: Some(parent.tip),
            timestamp,
            target: expected_target(parent, height)?,
            nonce: 0,
            miner_public_key,
            tickets_root: merkle_root(&ticket_ids),
            candidate_hash: sidecar.as_ref().map(|sidecar| sidecar.header.hash()),
            post_state_root: ZERO_HASH,
            payout_commitment: ZERO_HASH,
            block_version: 0,
            extranonce: 0,
            reward_split,
        },
        tickets,
        sidecar,
    };
    if block.header.uses_stratum_pow() {
        block.header.block_version = STRATUM_BLOCK_VERSION;
    }
    check_header_encoding(&block.header)?;
    // Timestamp and all structural checks are deterministic. `timestamp` is also a safe `now`
    // value for locally constructed templates.
    validate_header_shell(parent, &block, timestamp)?;
    let (state, payouts) = transition(parent, &block)?;
    block.header.post_state_root = state.state_root();
    block.header.payout_commitment = tagged_hash(b"IUNA-PAYOUTS-v1", &payouts.canonical());
    Ok((block, payouts))
}

#[allow(clippy::too_many_arguments)]
fn mine_child_until_with_counter(
    parent: &ConsensusState,
    timestamp: u64,
    miner_public_key: PublicKey,
    tickets: Vec<TicketTransaction>,
    sidecar: Option<Sidecar>,
    workers: usize,
    stop: &AtomicBool,
    hashes: Option<&AtomicU64>,
) -> Result<Option<(HeartbeatBlock, ConsensusState)>> {
    if workers == 0 {
        return Err(ConsensusError::Invalid(
            "mining requires at least one worker",
        ));
    }
    let mut block = child_template(
        parent,
        timestamp,
        miner_public_key,
        Vec::new(),
        tickets,
        sidecar,
    )?;
    if !mine_nonce_with_workers(&mut block.header, workers, stop, hashes)? {
        return Ok(None);
    }
    let state = apply_block(parent, &block, timestamp)?;
    Ok(Some((block, state)))
}

fn transition(
    parent: &ConsensusState,
    block: &HeartbeatBlock,
) -> Result<(ConsensusState, PayoutBreakdown)> {
    let block_height = block.header.height;
    let (mut state, mut payouts) = apply_ledger_stage(parent, block)?;

    apply_ticket_batch(&mut state, block_height, &block.tickets, &mut payouts)?;
    apply_lifecycle_payouts(&mut state, block_height, &mut payouts)?;
    credit_heartbeat_payout(
        &mut state,
        parent.tip,
        &block.header,
        block.sidecar.as_ref().map(|sidecar| sidecar.header.hash()),
        &payouts,
    )?;

    if state.tickets.len() > MAX_TRACKED_TICKETS {
        return Err(ConsensusError::Invalid("tracked ticket cap exceeded"));
    }
    if state.monetary_total()? != state.minted {
        return Err(ConsensusError::Invalid("monetary invariant violated"));
    }
    if state.minted > MAX_MONEY {
        return Err(ConsensusError::Invalid("money supply exceeds MAX_MONEY"));
    }

    state.tip_timestamp = block.header.timestamp;
    state.tip_target = block.header.target;
    state.recent_timestamps.push(block.header.timestamp);
    if state.recent_timestamps.len() > MEDIAN_TIME_WINDOW {
        state.recent_timestamps.remove(0);
    }
    state.chainwork += block_work(&block.header.target)?;
    if block.sidecar.is_some() {
        // The including Heartbeat hash is filled in only after the state root and PoW are verified.
        state.ledger_parent_anchor = ZERO_HASH;
    }
    Ok((state, payouts))
}

/// First stage of `transition`: the child-height state with the sidecar and settlement applied.
fn apply_ledger_stage(
    parent: &ConsensusState,
    block: &HeartbeatBlock,
) -> Result<(ConsensusState, PayoutBreakdown)> {
    let block_height = block.header.height;
    let selected_winner = validate_sidecar_selection(parent, block)?;
    let mut state = parent.clone();
    // The transition below is evaluated at the child height.  In particular, ticket
    // `remaining` and the monetary invariant must include the current lifecycle slice.
    state.height = block_height;
    let mut payouts = PayoutBreakdown::default();

    if let Some((sidecar, winner)) = block.sidecar.as_ref().zip(selected_winner.as_ref()) {
        let transaction_fees = apply_ledger_batch(
            &mut state,
            &sidecar.transactions,
            sidecar.header.lottery_height,
        )?;
        (payouts.heartbeat_fees, payouts.winner_fees) = split_transaction_fees(transaction_fees);
        payouts.subsidy = subsidy(state.ledger_blocks, state.minted)?;
        state.minted = checked_add(state.minted, payouts.subsidy)?;
        state.ledger_blocks = state
            .ledger_blocks
            .checked_add(1)
            .ok_or(ConsensusError::Arithmetic)?;
        credit_settlement_outputs(
            &mut state,
            parent.tip,
            block_height,
            sidecar.header.hash(),
            winner,
            block.header.miner_public_key,
            &payouts,
        )?;
    }
    Ok((state, payouts))
}

/// Returns `Ok(false)` when `stop` was set before a valid nonce was found.
fn mine_nonce_with_workers(
    header: &mut HeartbeatHeader,
    workers: usize,
    stop: &AtomicBool,
    hashes: Option<&AtomicU64>,
) -> Result<bool> {
    let template = header.clone();
    let found = Arc::new(AtomicBool::new(false));
    let result = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for worker in 0..workers {
            let candidate = template.clone();
            let found = Arc::clone(&found);
            let mut counter = HashCounter::new(hashes);
            handles.push(scope.spawn(move || {
                let halt = || found.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed);
                let mined = if candidate.uses_stratum_pow() {
                    search_stratum(
                        candidate,
                        worker as u64,
                        workers as u64,
                        &halt,
                        &mut counter,
                    )
                } else {
                    search_legacy(
                        candidate,
                        worker as u64,
                        workers as u64,
                        &halt,
                        &mut counter,
                    )
                };
                counter.flush();
                if mined.is_some() {
                    found.store(true, Ordering::Relaxed);
                }
                mined
            }));
        }
        handles
            .into_iter()
            .find_map(|handle| handle.join().ok().flatten())
    });
    let Some(mined) = result else {
        if stop.load(Ordering::Relaxed) {
            return Ok(false);
        }
        return Err(ConsensusError::Arithmetic);
    };
    *header = mined;
    Ok(true)
}

/// Adds attempted hashes to the shared counter in batches, so workers do not contend on it.
struct HashCounter<'a> {
    shared: Option<&'a AtomicU64>,
    unreported: u64,
}

impl<'a> HashCounter<'a> {
    fn new(shared: Option<&'a AtomicU64>) -> Self {
        Self {
            shared,
            unreported: 0,
        }
    }

    fn add(&mut self) {
        self.unreported += 1;
        if self.unreported == 1_024 {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if let Some(shared) = self.shared {
            shared.fetch_add(self.unreported, Ordering::Relaxed);
        }
        self.unreported = 0;
    }
}

/// Worker `worker` of `stride` tries nonces `worker`, `worker + stride`, and so on.
fn search_legacy(
    mut candidate: HeartbeatHeader,
    worker: u64,
    stride: u64,
    halt: &dyn Fn() -> bool,
    counter: &mut HashCounter,
) -> Option<HeartbeatHeader> {
    let mut nonce = worker;
    loop {
        if halt() {
            return None;
        }
        candidate.nonce = nonce;
        counter.add();
        if candidate.hash() <= candidate.target {
            return Some(candidate);
        }
        nonce = nonce.checked_add(stride)?;
    }
}

/// Worker `worker` of `stride` takes extranonces `worker`, `worker + stride`, and so on, and tries
/// every 32-bit nonce under each. The first 64 header bytes stay fixed for one extranonce, so
/// their SHA-256 state is computed once.
fn search_stratum(
    mut candidate: HeartbeatHeader,
    worker: u64,
    stride: u64,
    halt: &dyn Fn() -> bool,
    counter: &mut HashCounter,
) -> Option<HeartbeatHeader> {
    let (prefix, suffix) = candidate.coinbase_parts();
    let bits = compact_target(&candidate.target);
    let parent = candidate.parent.unwrap_or(ZERO_HASH);
    let mut extranonce = worker;
    loop {
        let merkle_root = coinbase_merkle_root(&prefix, extranonce, &suffix);
        let header = stratum_header_from(
            candidate.block_version,
            &parent,
            &merkle_root,
            candidate.timestamp as u32,
            bits,
            0,
        );
        let mut midstate = Sha256::new();
        midstate.update(&header[..64]);
        let mut tail = [0; 16];
        tail.copy_from_slice(&header[64..]);
        for nonce in 0..=u32::MAX {
            if nonce % 1_024 == 0 && halt() {
                return None;
            }
            tail[12..].copy_from_slice(&nonce.to_le_bytes());
            let mut hasher = midstate.clone();
            hasher.update(tail);
            let mut hash: Hash = Sha256::digest(hasher.finalize()).into();
            hash.reverse();
            counter.add();
            if hash <= candidate.target {
                candidate.extranonce = extranonce;
                candidate.nonce = u64::from(nonce);
                return Some(candidate);
            }
        }
        extranonce = extranonce.checked_add(stride)?;
    }
}

fn validate_header_shell(parent: &ConsensusState, block: &HeartbeatBlock, now: u64) -> Result<()> {
    let header = &block.header;
    if header.protocol_version != PROTOCOL_VERSION || header.network != chain_params().id {
        return Err(ConsensusError::Invalid("wrong protocol or network"));
    }
    if header.height != next_height(parent.height)? || header.parent != Some(parent.tip) {
        return Err(ConsensusError::Invalid("block is not a direct child"));
    }
    if header.timestamp <= parent.median_time_past()?
        || header.timestamp > now.saturating_add(MAX_FUTURE_TIME_SECS)
    {
        return Err(ConsensusError::Invalid(
            "timestamp outside consensus bounds",
        ));
    }
    if header.target != expected_target(parent, header.height)? {
        return Err(ConsensusError::Invalid("incorrect ASERT target"));
    }
    check_body_commitments(block)
}

/// Whether the body is the one the header commits to. Block IDs cover the header alone, so without
/// this anyone could attach another body to an honest block's hash. The order checks belong here:
/// `merkle_root` repeats the last node of an odd level, so a list and the same list with its tail
/// repeated share a root, and only strictly ascending IDs leave a single body per root. So does
/// the layout check, as a transaction ID only names one transaction within a single layout.
fn check_body_commitments(block: &HeartbeatBlock) -> Result<()> {
    let header = &block.header;
    if block.canonical_size() > MAX_HEARTBEAT_BLOCK_BYTES {
        return Err(ConsensusError::Invalid("Heartbeat block exceeds 16 KiB"));
    }
    if block
        .sidecar
        .as_ref()
        .is_some_and(|sidecar| sidecar.canonical().len() > MAX_LEDGER_SIDECAR_BYTES)
    {
        return Err(ConsensusError::Invalid("Ledger sidecar exceeds 512 KiB"));
    }
    let ticket_ids = block
        .tickets
        .iter()
        .map(TicketTransaction::id)
        .collect::<Vec<_>>();
    ensure_canonical_order(
        ticket_ids.iter().copied(),
        "mining tickets are not in canonical order",
    )?;
    if header.tickets_root != merkle_root(&ticket_ids) {
        return Err(ConsensusError::Invalid("incorrect ticket Merkle root"));
    }
    if header.candidate_hash != block.sidecar.as_ref().map(|sidecar| sidecar.header.hash()) {
        return Err(ConsensusError::Invalid("candidate commitment mismatch"));
    }
    if let Some(sidecar) = &block.sidecar {
        check_sidecar_commitments(sidecar)?;
    }
    Ok(())
}

fn check_sidecar_commitments(sidecar: &Sidecar) -> Result<()> {
    if sidecar.canonical().len() > MAX_LEDGER_SIDECAR_BYTES {
        return Err(ConsensusError::Invalid("Ledger sidecar exceeds 512 KiB"));
    }
    if !sidecar
        .transactions
        .iter()
        .all(Transaction::has_unambiguous_layout)
    {
        return Err(ConsensusError::Invalid("invalid transaction layout"));
    }
    let transaction_ids = sidecar
        .transactions
        .iter()
        .map(Transaction::id)
        .collect::<Vec<_>>();
    ensure_canonical_order(
        transaction_ids.iter().copied(),
        "Ledger transactions are not in canonical order",
    )?;
    if sidecar.header.transactions_root != merkle_root(&transaction_ids) {
        return Err(ConsensusError::Invalid("invalid candidate header"));
    }
    Ok(())
}

fn validate_sidecar_selection(
    parent: &ConsensusState,
    block: &HeartbeatBlock,
) -> Result<Option<Winner>> {
    let selection = inclusion_winners(parent, block.header.height)?;

    let Some(sidecar) = &block.sidecar else {
        if selection.required.is_none() {
            return Ok(None);
        }
        return Err(ConsensusError::Invalid(
            "deadline winner requires a sidecar",
        ));
    };
    if sidecar.header.version != PROTOCOL_VERSION
        || sidecar.header.parent_anchor != parent.ledger_parent_anchor
    {
        return Err(ConsensusError::Invalid("invalid candidate header"));
    }
    let winner = eligible_sidecar_winner(parent, sidecar, selection.available)?;
    match selection.required {
        Some(required) if required != winner => {
            return Err(ConsensusError::Invalid(
                "candidate does not use mandatory deadline winner",
            ));
        }
        Some(_) => {
            if !sidecar.transactions.is_empty() || !sidecar.header.signature.is_empty() {
                return Err(ConsensusError::Invalid(
                    "deadline fallback must be empty and unsigned",
                ));
            }
        }
        None => {
            if sidecar.transactions.is_empty() {
                return Err(ConsensusError::Invalid(
                    "pre-deadline candidate must contain transactions",
                ));
            }
            verify_signature(
                &winner.mining_public_key,
                &sidecar.header.signing_digest(),
                &sidecar.header.signature,
            )?;
        }
    }
    Ok(Some(winner))
}

fn eligible_sidecar_winner(
    parent: &ConsensusState,
    sidecar: &Sidecar,
    available: impl IntoIterator<Item = Winner>,
) -> Result<Winner> {
    if sidecar.header.version != PROTOCOL_VERSION
        || sidecar.header.parent_anchor != parent.ledger_parent_anchor
    {
        return Err(ConsensusError::Invalid("invalid candidate header"));
    }
    available
        .into_iter()
        .find(|winner| {
            winner.ticket_id == sidecar.header.ticket_id
                && winner.slot == sidecar.header.slot
                && winner.output == sidecar.header.lottery_output
                && winner.heartbeat == sidecar.header.lottery_heartbeat
                && winner.heartbeat_height == sidecar.header.lottery_height
                && winner.parent_anchor == sidecar.header.parent_anchor
        })
        .ok_or(ConsensusError::Invalid(
            "candidate does not reference an eligible winner",
        ))
}

fn compare_winners(left: &Winner, right: &Winner) -> std::cmp::Ordering {
    let left_cross = BigUint::from_bytes_be(&left.output) * BigUint::from(right.weight);
    let right_cross = BigUint::from_bytes_be(&right.output) * BigUint::from(left.weight);
    left_cross
        .cmp(&right_cross)
        .then_with(|| left.ticket_id.cmp(&right.ticket_id))
}

/// The effects of a checked Ledger batch. Every input is read from the state before the batch, so
/// a batch never spends its own outputs and checking it needs no copy of the UTXO set.
///
/// Height-dependent rules (activation and refund timeouts) use the Ledger reference height: the
/// candidate's `lottery_height`. It is signed in the candidate header and never above the height
/// of the Heartbeat block that includes it, so a candidate stays valid wherever it is included and
/// a timeout can never pass early.
struct LedgerBatch {
    spent: BTreeSet<OutPoint>,
    created: Vec<(OutPoint, Output)>,
    fees: Amount,
}

fn check_ledger_batch(
    utxos: &BTreeMap<OutPoint, Output>,
    transactions: &[Transaction],
    reference_height: u64,
) -> Result<LedgerBatch> {
    ensure_canonical_order(
        transactions.iter().map(Transaction::id),
        "Ledger transactions are not in canonical order",
    )?;
    let mut spent = BTreeSet::new();
    let mut created = Vec::new();
    let mut fees = 0u64;
    for transaction in transactions {
        validate_transaction_shape(transaction, reference_height)?;
        let id = transaction.id();
        let values = input_values(
            utxos,
            transaction
                .inputs
                .iter()
                .map(|input| &input.previous_output),
            "missing Ledger input",
        )?;
        let digests = transaction.signing_digests(&values)?;
        let mut inputs = 0u64;
        for (index, input) in transaction.inputs.iter().enumerate() {
            if !spent.insert(input.previous_output.clone()) {
                return Err(ConsensusError::Invalid("duplicate input in Ledger batch"));
            }
            let previous = utxos
                .get(&input.previous_output)
                .ok_or(ConsensusError::Invalid("missing Ledger input"))?;
            if previous.owner != input.owner() {
                return Err(ConsensusError::Invalid("Ledger input owner mismatch"));
            }
            verify_input(input, &digests.digest(index)?, reference_height)?;
            inputs = checked_add(inputs, previous.value)?;
        }
        let outputs = transaction.outputs.iter().try_fold(0u64, |sum, output| {
            if output.value == 0 {
                return Err(ConsensusError::Invalid("zero-valued transaction output"));
            }
            checked_add(sum, output.value)
        })?;
        fees = checked_add(
            fees,
            inputs
                .checked_sub(outputs)
                .ok_or(ConsensusError::Invalid("transaction creates value"))?,
        )?;
        for (index, output) in transaction.outputs.iter().enumerate() {
            created.push((
                OutPoint {
                    transaction_id: id,
                    output_index: index as u32,
                },
                output.clone(),
            ));
        }
    }
    Ok(LedgerBatch {
        spent,
        created,
        fees,
    })
}

fn apply_ledger_batch(
    state: &mut ConsensusState,
    transactions: &[Transaction],
    reference_height: u64,
) -> Result<Amount> {
    let batch = check_ledger_batch(&state.utxos, transactions, reference_height)?;
    for point in batch.spent {
        state.utxos.remove(&point);
    }
    for (point, output) in batch.created {
        if state.utxos.insert(point, output).is_some() {
            return Err(ConsensusError::Invalid("duplicate transaction output ID"));
        }
    }
    Ok(batch.fees)
}

/// The same result as applying `created` after removing `spent`, without touching `utxos`.
fn ensure_new_outputs<'a>(
    utxos: &BTreeMap<OutPoint, Output>,
    spent: &BTreeSet<OutPoint>,
    created: impl IntoIterator<Item = &'a OutPoint>,
    error: &'static str,
) -> Result<()> {
    let mut seen = BTreeSet::new();
    for point in created {
        if !seen.insert(point) || (utxos.contains_key(point) && !spent.contains(point)) {
            return Err(ConsensusError::Invalid(error));
        }
    }
    Ok(())
}

/// The effects of a checked ticket batch; like a Ledger batch, it only reads the prior state.
struct TicketBatch {
    spent: BTreeSet<OutPoint>,
    changes: Vec<(OutPoint, Output)>,
    records: Vec<TrackedTicket>,
    fees: Amount,
}

fn check_ticket_batch(
    state: &ConsensusState,
    height: u64,
    tickets: &[TicketTransaction],
) -> Result<TicketBatch> {
    ensure_canonical_order(
        tickets.iter().map(TicketTransaction::id),
        "mining tickets are not in canonical order",
    )?;
    let utxos = &state.utxos;
    let next_reward = subsidy(state.ledger_blocks, state.minted)?;
    let mut spent = BTreeSet::new();
    let mut changes = Vec::new();
    let mut records = Vec::new();
    let mut fees = 0u64;
    for ticket in tickets {
        if ticket.version != PROTOCOL_VERSION || ticket.inputs.is_empty() {
            return Err(ConsensusError::Invalid("invalid ticket shape"));
        }
        if ticket.budget < minimum_ticket_budget(ticket.duration, next_reward)? {
            return Err(ConsensusError::Invalid(
                "ticket budget below consensus minimum",
            ));
        }
        if ticket
            .change
            .as_ref()
            .is_some_and(|output| output.value == 0)
        {
            return Err(ConsensusError::Invalid("zero-valued ticket change"));
        }
        let id = ticket.id();
        let values = input_values(
            utxos,
            ticket.inputs.iter().map(|input| &input.previous_output),
            "missing ticket input",
        )?;
        let digests = ticket.signing_digests(&values)?;
        for (index, input) in ticket.inputs.iter().enumerate() {
            if !spent.insert(input.previous_output.clone()) {
                return Err(ConsensusError::Invalid("duplicate input in ticket batch"));
            }
            let previous = utxos
                .get(&input.previous_output)
                .ok_or(ConsensusError::Invalid("missing ticket input"))?;
            if previous.owner != address_from_public_key(&input.public_key) {
                return Err(ConsensusError::Invalid("ticket input owner mismatch"));
            }
            verify_signature(&input.public_key, &digests.digest(index)?, &input.signature)?;
        }
        let fee = ticket_fee(utxos, ticket).ok_or(ConsensusError::Invalid(
            "ticket inputs do not cover budget and change",
        ))?;
        if fee == 0 {
            return Err(ConsensusError::Invalid(
                "ticket inclusion fee must be positive",
            ));
        }
        fees = checked_add(fees, fee)?;
        if let Some(change) = &ticket.change {
            changes.push((
                OutPoint {
                    transaction_id: id,
                    output_index: 0,
                },
                change.clone(),
            ));
        }
        records.push(TrackedTicket {
            id,
            included_height: height,
            budget: ticket.budget,
            duration: ticket.duration,
            mining_public_key: ticket.mining_public_key,
            lottery_seed: ticket.lottery_seed,
        });
    }
    Ok(TicketBatch {
        spent,
        changes,
        records,
        fees,
    })
}

fn apply_ticket_batch(
    state: &mut ConsensusState,
    height: u64,
    tickets: &[TicketTransaction],
    payouts: &mut PayoutBreakdown,
) -> Result<()> {
    let batch = check_ticket_batch(state, height, tickets)?;
    payouts.inclusion_fees = checked_add(payouts.inclusion_fees, batch.fees)?;
    for point in batch.spent {
        state.utxos.remove(&point);
    }
    for (point, output) in batch.changes {
        if state.utxos.insert(point, output).is_some() {
            return Err(ConsensusError::Invalid("duplicate ticket change ID"));
        }
    }
    for record in batch.records {
        if state.tickets.insert(record.id, record).is_some() {
            return Err(ConsensusError::Invalid("duplicate tracked ticket ID"));
        }
    }
    Ok(())
}

fn apply_lifecycle_payouts(
    state: &mut ConsensusState,
    height: u64,
    payouts: &mut PayoutBreakdown,
) -> Result<()> {
    let mut completed = Vec::new();
    for ticket in state.tickets.values() {
        let offset = height
            .checked_sub(ticket.included_height)
            .ok_or(ConsensusError::Arithmetic)?;
        if offset < ticket.lifecycle_length() {
            payouts.expenditure = checked_add(payouts.expenditure, ticket.payout_at(offset)?)?;
        }
        if offset.checked_add(1).ok_or(ConsensusError::Arithmetic)? == ticket.lifecycle_length() {
            if ticket.remaining_after(ticket.lifecycle_length())? != 0 {
                return Err(ConsensusError::Invalid("completed ticket retains value"));
            }
            completed.push(ticket.id);
        }
    }
    for id in completed {
        state.tickets.remove(&id);
    }
    Ok(())
}

/// The transaction ID of the outputs paying a Ledger block's winner: the subsidy at output 0 and
/// the winner's fee share at output 1, each present only when nonzero. Settlement happens before
/// the ticket stage, so only the Ledger amounts of `payouts` are committed.
pub fn ledger_settlement_id(
    parent: Hash,
    height: u64,
    candidate_hash: Hash,
    ticket_id: Hash,
    heartbeat_miner: PublicKey,
    payouts: &PayoutBreakdown,
) -> Hash {
    let ledger_payouts = PayoutBreakdown {
        subsidy: payouts.subsidy,
        winner_fees: payouts.winner_fees,
        heartbeat_fees: payouts.heartbeat_fees,
        inclusion_fees: 0,
        expenditure: 0,
    };
    let mut preimage = Vec::new();
    preimage.extend_from_slice(&parent);
    put_u64(&mut preimage, height);
    preimage.extend_from_slice(&candidate_hash);
    preimage.extend_from_slice(&ticket_id);
    preimage.extend_from_slice(&heartbeat_miner);
    preimage.extend_from_slice(&ledger_payouts.canonical());
    tagged_hash(b"IUNA-LEDGER-SETTLEMENT-v1", &preimage)
}

/// The transaction ID of a Heartbeat miner's single payout output, which exists only when the
/// Heartbeat total is nonzero. `candidate_hash` names the carried Ledger block, if any.
pub fn heartbeat_payout_id(
    parent: Hash,
    height: u64,
    miner: PublicKey,
    reward_split: &[RewardShare],
    candidate_hash: Option<Hash>,
    payouts: &PayoutBreakdown,
) -> Hash {
    let mut preimage = Vec::new();
    preimage.extend_from_slice(&parent);
    put_u64(&mut preimage, height);
    preimage.extend_from_slice(&miner);
    preimage.extend_from_slice(&candidate_hash.unwrap_or(ZERO_HASH));
    preimage.extend_from_slice(&payouts.canonical());
    // Only split payouts commit to their split, so earlier payout IDs stay what they were.
    if !reward_split.is_empty() {
        put_reward_split(&mut preimage, reward_split);
    }
    tagged_hash(b"IUNA-HEARTBEAT-PAYOUT-v1", &preimage)
}

fn credit_settlement_outputs(
    state: &mut ConsensusState,
    parent: Hash,
    height: u64,
    candidate_hash: Hash,
    winner: &Winner,
    heartbeat_miner: PublicKey,
    payouts: &PayoutBreakdown,
) -> Result<()> {
    let settlement = ledger_settlement_id(
        parent,
        height,
        candidate_hash,
        winner.ticket_id,
        heartbeat_miner,
        payouts,
    );
    if payouts.subsidy > 0 {
        state.utxos.insert(
            OutPoint {
                transaction_id: settlement,
                output_index: 0,
            },
            Output {
                owner: address_from_public_key(&winner.mining_public_key),
                value: payouts.subsidy,
            },
        );
    }
    if payouts.winner_fees > 0 {
        state.utxos.insert(
            OutPoint {
                transaction_id: settlement,
                output_index: 1,
            },
            Output {
                owner: address_from_public_key(&winner.mining_public_key),
                value: payouts.winner_fees,
            },
        );
    }
    Ok(())
}

fn credit_heartbeat_payout(
    state: &mut ConsensusState,
    parent: Hash,
    header: &HeartbeatHeader,
    candidate_hash: Option<Hash>,
    payouts: &PayoutBreakdown,
) -> Result<()> {
    let total = payouts.heartbeat_total()?;
    if total == 0 {
        return Ok(());
    }
    let id = heartbeat_payout_id(
        parent,
        header.height,
        header.miner_public_key,
        &header.reward_split,
        candidate_hash,
        payouts,
    );
    for (output_index, output) in
        heartbeat_payout_outputs(&header.miner_public_key, &header.reward_split, total)?
    {
        let point = OutPoint {
            transaction_id: id,
            output_index,
        };
        if state.utxos.insert(point, output).is_some() {
            return Err(ConsensusError::Invalid("duplicate Heartbeat payout ID"));
        }
    }
    Ok(())
}

fn validate_transaction_shape(transaction: &Transaction, reference_height: u64) -> Result<()> {
    let version_valid = match transaction.version {
        PROTOCOL_VERSION => transaction.legacy_layout(),
        TRANSACTION_VERSION => reference_height >= chain_params().transaction_v4_height,
        _ => false,
    };
    if !version_valid || transaction.inputs.is_empty() || transaction.outputs.is_empty() {
        return Err(ConsensusError::Invalid("invalid transaction shape"));
    }
    Ok(())
}

/// Checks that an input's witness satisfies its condition. The owner address was already matched
/// against the spent output.
fn verify_input(input: &Input, digest: &Hash, reference_height: u64) -> Result<()> {
    let signer = match (&input.condition, &input.witness) {
        (Condition::Key(key), Witness::Key { .. }) => key,
        (Condition::Htlc(htlc), Witness::HtlcClaim { preimage, .. }) => {
            if <[u8; 32]>::from(Sha256::digest(preimage)) != htlc.payment_hash {
                return Err(ConsensusError::Invalid(
                    "HTLC preimage does not match its hash",
                ));
            }
            &htlc.recipient
        }
        (Condition::Htlc(htlc), Witness::HtlcRefund { .. }) => {
            if reference_height < htlc.timeout_height {
                return Err(ConsensusError::Invalid("HTLC refund before its timeout"));
            }
            &htlc.refund
        }
        _ => {
            return Err(ConsensusError::Invalid(
                "input witness does not match its condition",
            ));
        }
    };
    verify_key_signature(signer, digest, input.signature())
}

fn verify_key_signature(key: &KeyRef, message: &[u8], signature: &[u8]) -> Result<()> {
    if key.scheme != SCHEME_ED25519 {
        return Err(ConsensusError::Invalid("unknown signature scheme"));
    }
    verify_signature(&key.public_key, message, signature)
}

/// Signatures already verified, as hashes of key, message and signature. Verification is a pure
/// function of those three, so a hit is as good as checking again. Every tip change re-validates
/// the whole mempool; without this it re-verified every input's signature under the node lock.
/// Two generations bound the memory: when the newer one fills, the older one is dropped.
struct SignatureCache {
    current: std::collections::HashSet<Hash>,
    previous: std::collections::HashSet<Hash>,
}

const SIGNATURE_CACHE_GENERATION: usize = 1 << 18;

static SIGNATURE_CACHE: std::sync::Mutex<Option<SignatureCache>> = std::sync::Mutex::new(None);

#[cfg(test)]
thread_local! {
    /// Signatures this thread actually verified, so tests can see what the cache saves.
    static SIGNATURE_VERIFICATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn signature_verifications() -> u64 {
    SIGNATURE_VERIFICATIONS.with(std::cell::Cell::get)
}

fn verify_signature(public_key: &PublicKey, message: &[u8], signature: &[u8]) -> Result<()> {
    let mut entry = Vec::with_capacity(public_key.len() + 8 + message.len() + signature.len());
    entry.extend_from_slice(public_key);
    put_bytes(&mut entry, message);
    entry.extend_from_slice(signature);
    let entry = tagged_hash(b"IUNA-SIGNATURE-CACHE-v1", &entry);
    // A poisoned lock only costs the cache, never a verification.
    if SIGNATURE_CACHE.lock().is_ok_and(|cache| {
        cache
            .as_ref()
            .is_some_and(|cache| cache.current.contains(&entry) || cache.previous.contains(&entry))
    }) {
        return Ok(());
    }

    let key = VerifyingKey::from_bytes(public_key)
        .map_err(|_| ConsensusError::Invalid("invalid Ed25519 public key"))?;
    let signature = Signature::from_slice(signature)
        .map_err(|_| ConsensusError::Invalid("invalid Ed25519 signature length"))?;
    #[cfg(test)]
    SIGNATURE_VERIFICATIONS.with(|count| count.set(count.get() + 1));
    key.verify(message, &signature)
        .map_err(|_| ConsensusError::Invalid("invalid Ed25519 signature"))?;

    if let Ok(mut cache) = SIGNATURE_CACHE.lock() {
        let cache = cache.get_or_insert_with(|| SignatureCache {
            current: std::collections::HashSet::new(),
            previous: std::collections::HashSet::new(),
        });
        if cache.current.len() >= SIGNATURE_CACHE_GENERATION {
            cache.previous = std::mem::take(&mut cache.current);
        }
        cache.current.insert(entry);
    }
    Ok(())
}

pub fn merkle_root(leaves: &[Hash]) -> Hash {
    if leaves.is_empty() {
        return tagged_hash(b"IUNA-MERKLE-EMPTY-v1", &[]);
    }
    let mut level = leaves
        .iter()
        .map(|leaf| tagged_hash(b"IUNA-MERKLE-LEAF-v1", leaf))
        .collect::<Vec<_>>();
    while level.len() > 1 {
        if level.len() % 2 == 1 {
            level.push(*level.last().expect("non-empty Merkle level"));
        }
        level = level
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                let mut value = [0u8; 64];
                value[..32].copy_from_slice(&pair[0]);
                value[32..].copy_from_slice(&pair[1]);
                tagged_hash(b"IUNA-MERKLE-NODE-v1", &value)
            })
            .collect();
    }
    level[0]
}

pub fn tagged_hash(domain: &[u8], bytes: &[u8]) -> Hash {
    let mut hasher = Sha256::new();
    put_bytes_to_hasher(&mut hasher, domain);
    put_bytes_to_hasher(&mut hasher, bytes);
    hasher.finalize().into()
}

/// Commits an output to an Ed25519 key without publishing that key before it is spent.
pub fn address_from_public_key(public_key: &PublicKey) -> Address {
    tagged_hash(b"IUNA-ADDRESS-v1", public_key)
}

fn put_bytes_to_hasher(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn checked_add(left: u64, right: u64) -> Result<u64> {
    left.checked_add(right).ok_or(ConsensusError::Arithmetic)
}

fn checked_mul(left: u64, right: u64) -> Result<u64> {
    left.checked_mul(right).ok_or(ConsensusError::Arithmetic)
}

fn next_height(height: u64) -> Result<u64> {
    height.checked_add(1).ok_or(ConsensusError::Arithmetic)
}

fn biguint_hash(value: &BigUint) -> Result<Hash> {
    let bytes = value.to_bytes_be();
    if bytes.len() > 32 {
        return Err(ConsensusError::Arithmetic);
    }
    let mut hash = [0u8; 32];
    hash[32 - bytes.len()..].copy_from_slice(&bytes);
    Ok(hash)
}

fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_u32(out, bytes.len() as u32);
    out.extend_from_slice(bytes);
}

fn put_outpoint(out: &mut Vec<u8>, point: &OutPoint) {
    out.extend_from_slice(&point.transaction_id);
    put_u32(out, point.output_index);
}

fn put_output(out: &mut Vec<u8>, output: &Output) {
    out.extend_from_slice(&output.owner);
    put_u64(out, output.value);
}

fn ensure_canonical_order(ids: impl IntoIterator<Item = Hash>, error: &'static str) -> Result<()> {
    let mut previous = None;
    for id in ids {
        if previous.is_some_and(|previous| previous >= id) {
            return Err(ConsensusError::Invalid(error));
        }
        previous = Some(id);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    const GENESIS_SECRET: [u8; 32] = [
        0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c,
        0xc4, 0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae,
        0x7f, 0x60,
    ];

    fn ticket(budget: Amount, duration: u64, included_height: u64) -> TrackedTicket {
        TrackedTicket {
            id: [7; 32],
            included_height,
            budget,
            duration,
            mining_public_key: [8; 32],
            lottery_seed: [9; 32],
        }
    }

    fn extend(chain: &mut Chain, parent: &ConsensusState, miner: u8) -> ConsensusState {
        let timestamp = parent.tip_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        let (block, state) = mine_child(parent, timestamp, [miner; 32], Vec::new(), None).unwrap();
        chain.submit(block, timestamp).unwrap();
        state
    }

    #[test]
    fn pruned_states_are_rebuilt_exactly_and_old_forks_still_activate() {
        let mut chain = Chain::from_genesis().unwrap();
        chain.state_window = 2;
        chain.state_checkpoint_interval = 4;
        let mut history = vec![chain.tip().clone()];
        for _ in 0..7 {
            let tip = chain.tip().clone();
            history.push(extend(&mut chain, &tip, 31));
        }

        let mut kept = chain
            .states
            .values()
            .map(|state| state.height)
            .collect::<Vec<_>>();
        kept.sort_unstable();
        assert_eq!(kept, [0, 4, 5, 6, 7]);
        for state in &history {
            assert_eq!(chain.state(&state.tip).unwrap().as_ref(), state);
        }
        assert!(chain.state(&[1; 32]).is_none());

        // Heights 2 and 3 are gone, and a heavier branch can still fork from below them.
        let mut branch = history[1].clone();
        for _ in 0..7 {
            branch = extend(&mut chain, &branch, 32);
        }
        assert_eq!(chain.tip().tip, branch.tip);
        assert_eq!(chain.canonical_blocks().len(), 9);
    }

    fn kept_checkpoints(tip: u64) -> Vec<u64> {
        (1..=tip / STATE_CHECKPOINT_INTERVAL)
            .map(|index| index * STATE_CHECKPOINT_INTERVAL)
            .filter(|height| checkpoint_kept(*height, tip, STATE_CHECKPOINT_INTERVAL))
            .collect()
    }

    #[test]
    fn checkpoints_halve_towards_genesis() {
        let older: Vec<u64> = kept_checkpoints(1 << 20)
            .into_iter()
            .take_while(|height| *height <= 7 << 17)
            .collect();
        assert_eq!(older, [1 << 19, 3 << 18, 7 << 17]);

        for (tip, most) in [(1_000, 1), (10_000, 5), (525_600, 11), (10_512_000, 15)] {
            assert!(kept_checkpoints(tip).len() <= most + 8, "tip {tip}");
        }
    }

    #[test]
    fn a_dropped_checkpoint_never_returns_and_a_rebuild_stays_near_its_depth() {
        for tip in (0..12_000u64).step_by(61) {
            let (now, later) = (kept_checkpoints(tip), kept_checkpoints(tip + 61));
            assert!(
                later
                    .iter()
                    .all(|height| now.contains(height) || *height > tip)
            );

            for height in (0..tip).step_by(97) {
                let start = now.iter().rev().find(|kept| **kept <= height).unwrap_or(&0);
                assert!(height - start <= 2 * (tip - height) + STATE_CHECKPOINT_INTERVAL);
            }
        }
    }

    #[derive(Debug, Default)]
    struct MemoryArchive(std::sync::Mutex<BTreeMap<Hash, ConsensusState>>);

    impl StateArchive for MemoryArchive {
        fn put(&self, state: &ConsensusState) {
            self.0.lock().unwrap().insert(state.tip, state.clone());
        }

        fn get(&self, hash: &Hash) -> Option<ConsensusState> {
            self.0.lock().unwrap().get(hash).cloned()
        }

        fn retain(&self, keep: &dyn Fn(u64) -> bool) {
            self.0.lock().unwrap().retain(|_, state| keep(state.height));
        }
    }

    fn with_bad_root(parent: &ConsensusState, miner: u8) -> HeartbeatBlock {
        let timestamp = parent.tip_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        let (mut block, _) = mine_child(parent, timestamp, [miner; 32], Vec::new(), None).unwrap();
        block.header.post_state_root = [1; 32];
        while check_proof_of_work(&block.header).is_err() {
            block.header.nonce += 1;
        }
        block
    }

    #[test]
    fn a_deep_fork_block_costs_no_replay_until_its_branch_outweighs_the_tip() {
        let mut chain = Chain::from_genesis()
            .unwrap()
            .with_state_archive(Arc::new(UntouchableArchive))
            .with_state_retention(2, 4);
        let mut history = vec![chain.tip().clone()];
        for _ in 0..8 {
            let tip = chain.tip().clone();
            history.push(extend(&mut chain, &tip, 43));
        }
        let block = with_bad_root(&history[4], 44);
        let timestamp = block.header.timestamp;
        let hash = block.hash();

        assert_eq!(chain.submit(block.clone(), timestamp), Ok(false));
        assert_eq!(chain.submit(block, timestamp), Ok(false));

        assert!(chain.block(&hash).is_none());
        // Held, so a peer announcing it is not asked for it again.
        assert!(chain.has_block(&hash));
        assert!(!chain.has_block(&[0xee; 32]));
        assert_eq!(chain.tip().tip, history[8].tip);
    }

    #[test]
    fn a_fork_from_genesis_behind_the_window_waits_until_it_outweighs_the_tip() {
        let (mut chain, history) = eight_blocks();
        // Genesis keeps its state for good, but a branch from it is not validated or kept yet.
        let block = with_bad_root(&history[0], 45);
        let hash = block.hash();
        assert_eq!(chain.submit(block, history[1].tip_timestamp), Ok(false));
        assert!(chain.block(&hash).is_none());

        let (fork, mut state) = mine_child(
            &history[0],
            history[1].tip_timestamp,
            [46; 32],
            Vec::new(),
            None,
        )
        .unwrap();
        let fork_hash = fork.hash();
        assert_eq!(chain.submit(fork, state.tip_timestamp), Ok(false));
        assert!(chain.block(&fork_hash).is_none());
        // A branch that outweighs the tip still activates, exactly as before.
        for _ in 0..8 {
            let timestamp = state.tip_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
            let (block, next) = mine_child(&state, timestamp, [46; 32], Vec::new(), None).unwrap();
            chain.submit(block, timestamp).unwrap();
            state = next;
        }
        assert_eq!(chain.tip().tip, state.tip);
        assert!(chain.block(&fork_hash).is_some());
    }

    fn eight_blocks() -> (Chain, Vec<ConsensusState>) {
        let mut chain = Chain::from_genesis().unwrap().with_state_retention(2, 4);
        let mut history = vec![chain.tip().clone()];
        for _ in 0..8 {
            let tip = chain.tip().clone();
            history.push(extend(&mut chain, &tip, 49));
        }
        (chain, history)
    }

    fn solved(mut block: HeartbeatBlock) -> HeartbeatBlock {
        while check_proof_of_work(&block.header).is_err() {
            block.header.nonce += 1;
        }
        block
    }

    /// Mines a child of `parent` and applies it at `now`, after `change` edits the solved block.
    fn apply_edited(
        parent: &ConsensusState,
        timestamp: u64,
        now: u64,
        change: impl FnOnce(&mut HeartbeatBlock),
    ) -> Result<ConsensusState> {
        let (mut block, _) = mine_child(parent, timestamp, [50; 32], Vec::new(), None)?;
        change(&mut block);
        apply_block(parent, &solved(block), now)
    }

    #[test]
    fn each_header_commitment_is_checked_with_its_own_error() {
        let (_, history) = eight_blocks();
        let parent = &history[8];
        let timestamp = parent.tip_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        let edited =
            |change: fn(&mut HeartbeatBlock)| apply_edited(parent, timestamp, timestamp, change);
        assert!(edited(|_| ()).is_ok());
        type Edit = fn(&mut HeartbeatBlock);
        let cases: [(&str, Edit, &str); 8] = [
            (
                "other network",
                |block| block.header.network = TESTNET.id.to_owned(),
                "wrong protocol or network",
            ),
            (
                "other protocol version",
                |block| block.header.protocol_version += 1,
                "wrong protocol or network",
            ),
            (
                "skipped height",
                |block| block.header.height += 1,
                "block is not a direct child",
            ),
            (
                "other parent",
                |block| block.header.parent = Some([1; 32]),
                "block is not a direct child",
            ),
            (
                "payout commitment",
                |block| block.header.payout_commitment = ZERO_HASH,
                "invalid payout commitment",
            ),
            (
                "post-state root",
                |block| block.header.post_state_root = ZERO_HASH,
                "invalid post-state root",
            ),
            (
                "candidate without a sidecar",
                |block| block.header.candidate_hash = Some([1; 32]),
                "candidate commitment mismatch",
            ),
            (
                "tickets root",
                |block| block.header.tickets_root = [1; 32],
                "incorrect ticket Merkle root",
            ),
        ];
        for (name, change, error) in cases {
            assert_eq!(
                edited(change).map(|_| ()),
                Err(ConsensusError::Invalid(error)),
                "{name}"
            );
        }
    }

    #[test]
    fn timestamps_must_pass_the_median_and_stay_within_ten_minutes_of_the_clock() {
        let (_, history) = eight_blocks();
        let parent = &history[8];
        // Genesis and eight blocks 60 seconds apart: the median of nine is the fifth.
        let genesis = history[0].tip_timestamp;
        assert_eq!(parent.recent_timestamps.len(), 9);
        assert_eq!(parent.median_time_past().unwrap(), genesis + 4 * 60);
        let out_of_bounds = Err(ConsensusError::Invalid(
            "timestamp outside consensus bounds",
        ));
        let at =
            |timestamp: u64, now: u64| apply_edited(parent, timestamp, now, |_| ()).map(|_| ());
        let now = parent.tip_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        assert_eq!(at(genesis + 4 * 60, now), out_of_bounds);
        assert_eq!(at(genesis + 4 * 60 + 1, now), Ok(()));
        assert_eq!(at(now + MAX_FUTURE_TIME_SECS, now), Ok(()));
        assert_eq!(at(now + MAX_FUTURE_TIME_SECS + 1, now), out_of_bounds);
    }

    #[test]
    fn median_time_past_sorts_takes_the_upper_middle_and_keeps_eleven_timestamps() {
        let (_, mut state) = pinned_genesis().unwrap();
        state.recent_timestamps = vec![40, 10, 30, 20];
        assert_eq!(state.median_time_past().unwrap(), 30);
        state.recent_timestamps = vec![5, 1, 3];
        assert_eq!(state.median_time_past().unwrap(), 3);
        state.recent_timestamps.clear();
        assert_eq!(
            state.median_time_past(),
            Err(ConsensusError::Invalid("missing median-time-past context"))
        );

        let mut chain = Chain::from_genesis().unwrap();
        let mut tip = chain.tip().clone();
        for _ in 0..MEDIAN_TIME_WINDOW + 1 {
            tip = extend(&mut chain, &tip, 49);
        }
        assert_eq!(tip.recent_timestamps.len(), MEDIAN_TIME_WINDOW);
        assert_eq!(*tip.recent_timestamps.last().unwrap(), tip.tip_timestamp);
        assert_eq!(
            tip.median_time_past().unwrap(),
            tip.tip_timestamp - 5 * HEARTBEAT_TARGET_INTERVAL_SECS
        );
    }

    #[test]
    fn heartbeat_and_sidecar_sizes_are_limited_to_the_byte() {
        let (_, history) = eight_blocks();
        let parent = &history[8];
        let timestamp = parent.tip_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        let (block, _) = mine_child(parent, timestamp, [50; 32], Vec::new(), None).unwrap();
        // The size checks come first; a block exactly at a limit fails only later checks.
        let with_ticket_bytes = |size: usize| {
            let mut block = block.clone();
            let mut ticket = signed_ticket(&[], 1, 1, None, 1);
            ticket.inputs.push(TicketInput {
                previous_output: OutPoint {
                    transaction_id: [1; 32],
                    output_index: 0,
                },
                public_key: [2; 32],
                signature: Vec::new(),
            });
            block.tickets = vec![ticket];
            let padding = size - block.canonical_size();
            block.tickets[0].inputs[0].signature = vec![0; padding];
            assert_eq!(block.canonical_size(), size);
            apply_block(parent, &solved(block), timestamp)
        };
        assert_eq!(
            with_ticket_bytes(MAX_HEARTBEAT_BLOCK_BYTES).map(|_| ()),
            Err(ConsensusError::Invalid("incorrect ticket Merkle root"))
        );
        assert_eq!(
            with_ticket_bytes(MAX_HEARTBEAT_BLOCK_BYTES + 1).map(|_| ()),
            Err(ConsensusError::Invalid("Heartbeat block exceeds 16 KiB"))
        );

        let with_sidecar_bytes = |size: usize| {
            let mut transaction = signed_payment(&[], &[1]);
            transaction.inputs.push(Input {
                previous_output: OutPoint {
                    transaction_id: [1; 32],
                    output_index: 0,
                },
                condition: Condition::Key(KeyRef::ed25519([2; 32])),
                witness: Witness::Key {
                    signature: Vec::new(),
                },
            });
            let mut sidecar = Sidecar {
                header: CandidateHeader {
                    version: PROTOCOL_VERSION,
                    lottery_heartbeat: [3; 32],
                    lottery_height: 1,
                    parent_anchor: LEDGER_GENESIS_ANCHOR,
                    ticket_id: [4; 32],
                    slot: 0,
                    lottery_output: [5; 32],
                    transactions_root: [6; 32],
                    signature: Vec::new(),
                },
                transactions: vec![transaction],
            };
            let padding = size - sidecar.canonical().len();
            *sidecar.transactions[0].inputs[0].signature_mut() = vec![0; padding];
            assert_eq!(sidecar.canonical().len(), size);
            let mut block = block.clone();
            block.header.candidate_hash = Some(sidecar.header.hash());
            block.sidecar = Some(sidecar);
            apply_block(parent, &solved(block), timestamp)
        };
        assert_eq!(
            with_sidecar_bytes(MAX_LEDGER_SIDECAR_BYTES).map(|_| ()),
            Err(ConsensusError::Invalid("invalid candidate header"))
        );
        assert_eq!(
            with_sidecar_bytes(MAX_LEDGER_SIDECAR_BYTES + 1).map(|_| ()),
            Err(ConsensusError::Invalid("Ledger sidecar exceeds 512 KiB"))
        );
    }

    /// Every consensus hash that another implementation must reproduce, over fixed inputs. A
    /// change to any encoding, domain tag or field order shows up here as a changed vector.
    #[test]
    fn derived_ids_and_roots_match_their_known_answers() {
        let point = |byte: u8, index: u32| OutPoint {
            transaction_id: [byte; 32],
            output_index: index,
        };
        let transaction = Transaction {
            version: PROTOCOL_VERSION,
            inputs: vec![Input {
                previous_output: point(1, 2),
                condition: Condition::Key(KeyRef::ed25519([3; 32])),
                witness: Witness::Key {
                    signature: vec![4; 64],
                },
            }],
            outputs: vec![
                Output {
                    owner: [5; 32],
                    value: 6,
                },
                Output {
                    owner: [7; 32],
                    value: 8,
                },
            ],
        };
        let ticket = TicketTransaction {
            version: PROTOCOL_VERSION,
            inputs: vec![TicketInput {
                previous_output: point(9, 10),
                public_key: [11; 32],
                signature: vec![12; 64],
            }],
            budget: 13,
            duration: 14,
            mining_public_key: [15; 32],
            lottery_seed: [16; 32],
            change: Some(Output {
                owner: [17; 32],
                value: 18,
            }),
        };
        let candidate = CandidateHeader {
            version: PROTOCOL_VERSION,
            lottery_heartbeat: [19; 32],
            lottery_height: 20,
            parent_anchor: [21; 32],
            ticket_id: [22; 32],
            slot: 23,
            lottery_output: [24; 32],
            transactions_root: [25; 32],
            signature: vec![26; 64],
        };
        let payouts = PayoutBreakdown {
            subsidy: 27,
            winner_fees: 28,
            heartbeat_fees: 29,
            inclusion_fees: 30,
            expenditure: 31,
        };
        let (a, b, c) = ([32; 32], [33; 32], [34; 32]);
        let (mut state, _) = funded_genesis(&[35]);
        state
            .tickets
            .insert(ticket.id(), ticket_record(&ticket, 36));
        let (_, _, winner, _) = deadline_winner_fixture();

        let actual = [
            ("address", address_from_public_key(&[3; 32])),
            ("transaction id", transaction.id()),
            ("ticket id", ticket.id()),
            ("candidate hash", candidate.hash()),
            (
                "payout commitment",
                tagged_hash(b"IUNA-PAYOUTS-v1", &payouts.canonical()),
            ),
            (
                "ledger settlement id",
                ledger_settlement_id([37; 32], 38, [39; 32], [40; 32], [41; 32], &payouts),
            ),
            (
                "heartbeat payout id",
                heartbeat_payout_id([42; 32], 43, [44; 32], &[], Some([45; 32]), &payouts),
            ),
            (
                "heartbeat payout id without candidate",
                heartbeat_payout_id([42; 32], 43, [44; 32], &[], None, &payouts),
            ),
            ("merkle root of none", merkle_root(&[])),
            ("merkle root of one", merkle_root(&[a])),
            ("merkle root of two", merkle_root(&[a, b])),
            ("merkle root of three", merkle_root(&[a, b, c])),
            ("state root", state.state_root()),
            ("lottery output", winner.output),
            (
                "transaction signing digest",
                transaction.signing_digest(0, &[46]).unwrap(),
            ),
            (
                "ticket signing digest",
                ticket.signing_digest(0, &[47]).unwrap(),
            ),
            ("candidate signing digest", candidate.signing_digest()),
        ]
        .map(|(name, hash)| (name, hex_of(&hash)));
        let expected = [
            (
                "address",
                "17dba95a26baa7a2ce696e155012a40c2da86a43a8f587e907d589e7fe6a5c66",
            ),
            (
                "transaction id",
                "9f04e914861b347c6ecc2bd4e589b59f76b054f6b7ffbf47039ba41ec13594dd",
            ),
            (
                "ticket id",
                "93ab9c9f360927e1562e3531b2c25f3c61a0840a13908027f0c75fe6d0a1a1d7",
            ),
            (
                "candidate hash",
                "08a89822050e40f74576e8a5c8e036797f897eda9a49337a4f634bb3345212e4",
            ),
            (
                "payout commitment",
                "413b998341685ba2847fa7fe1fcf06c087241f6b5904ad9cb8e44b418d4deab3",
            ),
            (
                "ledger settlement id",
                "a577f551ffa4606f4b5e8e1c9c163c02aa0974a45e901a7d8e8868d47d2ddebb",
            ),
            (
                "heartbeat payout id",
                "f55b1ff659d14438833d485017910eece570f07654b67f867b69c20e22556612",
            ),
            (
                "heartbeat payout id without candidate",
                "7369113cafda7ee552c9273d0e6acc539a175d118bb74eed39af99eb44bc0203",
            ),
            (
                "merkle root of none",
                "a775eaaae2970cd0152be1a3cc4aac3c3d9be2cb7b9fbbfcd231e289231c9a33",
            ),
            (
                "merkle root of one",
                "349a5bbb2e839a0c368f616e2b2451d503cb91af919017525878963910866ebb",
            ),
            (
                "merkle root of two",
                "77523953120899a3f6dd63c3bf34574ca635f12bb6ca0d89d8fab2069c154a71",
            ),
            (
                "merkle root of three",
                "11e88afeef48d1a88ffe53a4b0b2a6c7480c6608171689ae5c333eb4c2c04a2e",
            ),
            (
                "state root",
                "cf360c3e098a668c42c14347e42cf76d048b55a0b005dcd1a4d6ff9acbbf7a33",
            ),
            (
                "lottery output",
                "00973b5bc489567547ce2f1b540dfd62ca413ba31cd582897dc3f53d62237264",
            ),
            (
                "transaction signing digest",
                "ef5fa9a7a2ccc7fe82fd2fcf38ea9aaee6e314ec522755c3859bc0267ba7668d",
            ),
            (
                "ticket signing digest",
                "865c431e52b5e2a70c2c66008522343646c1f880cbf769c712ecd8324234367b",
            ),
            (
                "candidate signing digest",
                "87167f907245d41805ebdff75c55baf6873cf16ac9f711ef00c2a351be39db18",
            ),
        ]
        .map(|(name, hex)| (name, hex.to_owned()));
        assert_eq!(actual, expected);
    }

    fn hex_of(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn ticket_record(ticket: &TicketTransaction, included_height: u64) -> TrackedTicket {
        TrackedTicket {
            id: ticket.id(),
            included_height,
            budget: ticket.budget,
            duration: ticket.duration,
            mining_public_key: ticket.mining_public_key,
            lottery_seed: ticket.lottery_seed,
        }
    }

    #[test]
    fn empty_payouts_create_no_outputs() {
        let (_, history) = eight_blocks();
        // No tickets and no Ledger block: the Heartbeat payout is zero and must not exist.
        for pair in history.windows(2) {
            assert_eq!(pair[1].utxos, pair[0].utxos);
        }
    }

    #[test]
    fn extreme_timestamps_clamp_the_target_without_a_huge_shift() {
        assert_eq!(
            next_target(&MAX_TARGET, Some(0), u64::MAX).unwrap(),
            MAX_TARGET
        );
        // One half-life late doubles the target, well below the clamp.
        let mut one = [0; 32];
        one[31] = 1;
        let doubled = next_target(
            &one,
            Some(0),
            HEARTBEAT_TARGET_INTERVAL_SECS + ASERT_HALF_LIFE_SECS as u64,
        );
        assert_eq!(
            BigUint::from_bytes_be(&doubled.unwrap()),
            BigUint::from(2u8)
        );
    }

    #[test]
    fn a_deferred_block_cannot_carry_a_timestamp_past_the_clock() {
        let (mut chain, history) = eight_blocks();
        let now = history[1].tip_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        let (mut block, _) = mine_child(&history[1], now, [50; 32], Vec::new(), None).unwrap();
        let honest = block.clone();
        block.header.timestamp = u64::MAX;
        let block = solved(block);

        assert_eq!(
            chain.submit(block, now),
            Err(ConsensusError::Invalid(
                "timestamp outside consensus bounds"
            ))
        );
        // Refused for now, not for good: the same goes for a node whose clock lags.
        let early = now - MAX_FUTURE_TIME_SECS - 1;
        assert!(chain.submit(honest.clone(), early).is_err());
        assert_eq!(chain.submit(honest, now), Ok(false));
    }

    #[test]
    fn a_live_block_that_fails_validation_is_not_validated_again() {
        let (mut chain, history) = eight_blocks();
        let bad = with_bad_root(&history[8], 52);
        let timestamp = bad.header.timestamp;

        assert!(matches!(
            chain.submit(bad.clone(), timestamp),
            Err(ConsensusError::Invalid(reason)) if reason != "block was already rejected"
        ));
        assert_eq!(
            chain.submit(bad, timestamp),
            Err(ConsensusError::Invalid("block was already rejected"))
        );
    }

    #[test]
    fn another_body_on_an_honest_hash_cannot_take_its_place() {
        let (mut chain, history) = eight_blocks();
        let now = history[1].tip_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        let (honest, _) = mine_child(&history[1], now, [51; 32], Vec::new(), None).unwrap();
        let mut mangled = honest.clone();
        mangled.tickets.push(TicketTransaction {
            version: PROTOCOL_VERSION,
            inputs: Vec::new(),
            budget: 1,
            duration: 1,
            mining_public_key: [1; 32],
            lottery_seed: [2; 32],
            change: None,
        });
        assert_eq!(mangled.hash(), honest.hash());

        assert_eq!(
            chain.submit(mangled, now),
            Err(ConsensusError::Invalid("incorrect ticket Merkle root"))
        );
        assert_eq!(chain.submit(honest, now), Ok(false));
    }

    fn sorted_by<T>(mut items: Vec<T>, id: impl Fn(&T) -> Hash) -> Vec<T> {
        items.sort_by_key(|item| id(item));
        items
    }

    #[test]
    fn a_repeated_ticket_tail_shares_the_root_but_not_the_block() {
        let tickets = sorted_by(
            (0..3u8)
                .map(|seed| TicketTransaction {
                    version: PROTOCOL_VERSION,
                    inputs: Vec::new(),
                    budget: 1,
                    duration: 1,
                    mining_public_key: [1; 32],
                    lottery_seed: [seed; 32],
                    change: None,
                })
                .collect(),
            TicketTransaction::id,
        );
        let (_, genesis) = pinned_genesis().unwrap();
        let (mut honest, _) = mine_child(
            &genesis,
            chain_params().genesis_timestamp + 60,
            [56; 32],
            Vec::new(),
            None,
        )
        .unwrap();
        honest.header.tickets_root = merkle_root(
            &tickets
                .iter()
                .map(TicketTransaction::id)
                .collect::<Vec<_>>(),
        );
        honest.tickets = tickets;
        assert_eq!(check_body_commitments(&honest), Ok(()));

        let mut mangled = honest.clone();
        mangled.tickets.push(mangled.tickets[2].clone());
        let ids = mangled
            .tickets
            .iter()
            .map(TicketTransaction::id)
            .collect::<Vec<_>>();
        assert_eq!(merkle_root(&ids), honest.header.tickets_root);

        assert_eq!(
            check_body_commitments(&mangled),
            Err(ConsensusError::Invalid(
                "mining tickets are not in canonical order"
            ))
        );
    }

    #[test]
    fn a_repeated_transaction_tail_shares_the_root_but_not_the_block() {
        let transactions = sorted_by(
            (1..=3u64)
                .map(|value| Transaction {
                    version: PROTOCOL_VERSION,
                    inputs: Vec::new(),
                    outputs: vec![Output {
                        owner: [1; 32],
                        value,
                    }],
                })
                .collect(),
            Transaction::id,
        );
        let sidecar = Sidecar {
            header: CandidateHeader {
                version: PROTOCOL_VERSION,
                lottery_heartbeat: [0; 32],
                lottery_height: 0,
                parent_anchor: [0; 32],
                ticket_id: [0; 32],
                slot: 0,
                lottery_output: [0; 32],
                transactions_root: merkle_root(
                    &transactions.iter().map(Transaction::id).collect::<Vec<_>>(),
                ),
                signature: Vec::new(),
            },
            transactions,
        };
        let (_, genesis) = pinned_genesis().unwrap();
        let (mut honest, _) = mine_child(
            &genesis,
            chain_params().genesis_timestamp + 60,
            [57; 32],
            Vec::new(),
            None,
        )
        .unwrap();
        honest.header.candidate_hash = Some(sidecar.header.hash());
        honest.sidecar = Some(sidecar);
        assert_eq!(check_body_commitments(&honest), Ok(()));

        let mut mangled = honest.clone();
        let body = mangled.sidecar.as_mut().unwrap();
        body.transactions.push(body.transactions[2].clone());

        assert_eq!(
            check_body_commitments(&mangled),
            Err(ConsensusError::Invalid(
                "Ledger transactions are not in canonical order"
            ))
        );
    }

    #[test]
    fn a_block_with_an_ambiguous_transaction_layout_is_not_remembered_as_rejected() {
        // An input that only the version 4 layout can express, in a version 3 transaction.
        let transaction = key_transaction(
            PROTOCOL_VERSION,
            KeyRef {
                scheme: 1,
                public_key: [3; 32],
            },
        );
        let sidecar = Sidecar {
            header: CandidateHeader {
                version: PROTOCOL_VERSION,
                lottery_heartbeat: [0; 32],
                lottery_height: 0,
                parent_anchor: [0; 32],
                ticket_id: [0; 32],
                slot: 0,
                lottery_output: [0; 32],
                transactions_root: merkle_root(&[transaction.id()]),
                signature: Vec::new(),
            },
            transactions: vec![transaction],
        };
        let mut chain = Chain::from_genesis().unwrap();
        let now = chain_params().genesis_timestamp + 60;
        let (mut block, _) = mine_child(chain.tip(), now, [57; 32], Vec::new(), None).unwrap();
        block.header.candidate_hash = Some(sidecar.header.hash());
        block.sidecar = Some(sidecar);
        while check_proof_of_work(&block.header).is_err() {
            block.header.nonce += 1;
        }

        // Its ID may belong to an honest block with another body, which must stay acceptable.
        assert_eq!(
            chain.submit(block, now),
            Err(ConsensusError::Invalid("invalid transaction layout"))
        );
        assert!(chain.rejected.is_empty());
    }

    #[test]
    fn a_clock_stepping_back_does_not_fail_a_buffered_block() {
        let (mut chain, history) = eight_blocks();
        let mut branch = history[1].clone();
        for _ in 0..6 {
            branch = extend(&mut chain, &branch, 58);
        }
        let now = branch.tip_timestamp;
        let ahead = now + MAX_FUTURE_TIME_SECS;
        let (ahead_block, ahead_state) =
            mine_child(&branch, ahead, [58; 32], Vec::new(), None).unwrap();
        assert_eq!(chain.submit(ahead_block, now), Ok(false));

        let (child, state) =
            mine_child(&ahead_state, now + 61, [58; 32], Vec::new(), None).unwrap();

        assert_eq!(chain.submit(child, now - 30), Ok(true));
        assert_eq!(chain.tip().tip, state.tip);
    }

    #[test]
    fn the_old_tip_survives_a_rollback_of_a_deep_activation() {
        let mut chain = Chain::from_genesis().unwrap().with_state_retention(0, 4);
        let mut history = vec![chain.tip().clone()];
        for _ in 0..3 {
            let tip = chain.tip().clone();
            history.push(extend(&mut chain, &tip, 52));
        }
        let old_tip = history[3].tip;
        let mut branch = history[1].clone();
        for _ in 0..3 {
            branch = extend(&mut chain, &branch, 53);
        }
        assert_eq!(chain.tip().tip, branch.tip);

        chain.rollback_submission(branch.tip, old_tip);

        assert_eq!(chain.tip().tip, old_tip);
    }

    #[test]
    fn a_failed_activation_leaves_nothing_behind_to_build_on() {
        let (mut chain, history) = eight_blocks();
        let mut branch = history[1].clone();
        for _ in 0..7 {
            branch = extend(&mut chain, &branch, 54);
        }
        let side = solved(
            mine_child(
                &history[1],
                branch.tip_timestamp,
                [55; 32],
                Vec::new(),
                None,
            )
            .unwrap()
            .0,
        );
        let timestamp = side.header.timestamp;
        assert_eq!(chain.submit(side, timestamp), Ok(false));

        assert!(
            chain
                .submit(with_bad_root(&branch, 54), timestamp + 60)
                .is_err()
        );

        assert!(chain.deferred.is_empty());
        assert_eq!(chain.deferred_bytes, 0);
    }

    #[test]
    fn a_heavy_invalid_branch_is_refused_once_and_never_replayed_again() {
        let mut chain = Chain::from_genesis().unwrap().with_state_retention(2, 4);
        let mut history = vec![chain.tip().clone()];
        for _ in 0..8 {
            let tip = chain.tip().clone();
            history.push(extend(&mut chain, &tip, 45));
        }
        // Valid up to the block before the last, which only then tips the balance.
        let mut branch = history[1].clone();
        for _ in 0..7 {
            branch = extend(&mut chain, &branch, 46);
        }
        let bad = with_bad_root(&branch, 46);
        let timestamp = bad.header.timestamp;
        let tip = history[8].tip;
        assert!(chain.submit(bad.clone(), timestamp).is_err());
        assert_eq!(chain.tip().tip, tip);
        assert!(chain.deferred.is_empty());
        assert!(chain.states.values().all(|state| state.height != 2));

        assert_eq!(
            chain.submit(bad, timestamp),
            Err(ConsensusError::Invalid("block was already rejected"))
        );
    }

    #[test]
    fn a_full_deferred_buffer_empties_and_later_children_are_unknown() {
        let mut chain = Chain::from_genesis().unwrap().with_state_retention(2, 4);
        let mut history = vec![chain.tip().clone()];
        for _ in 0..8 {
            let tip = chain.tip().clone();
            history.push(extend(&mut chain, &tip, 47));
        }
        chain.deferred_bytes = MAX_DEFERRED_BYTES;
        let timestamp = history[1].tip_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        let (block, state) =
            mine_child(&history[1], timestamp, [48; 32], Vec::new(), None).unwrap();

        assert_eq!(chain.submit(block, timestamp), Ok(false));
        assert!(chain.deferred.is_empty());
        assert_eq!(chain.deferred_bytes, 0);

        let timestamp = state.tip_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        let (child, _) = mine_child(&state, timestamp, [48; 32], Vec::new(), None).unwrap();
        assert_eq!(
            chain.submit(child, timestamp),
            Err(ConsensusError::Invalid("unknown block parent"))
        );
    }

    /// Proves that a code path never gets as far as reading a checkpoint.
    #[derive(Debug)]
    struct UntouchableArchive;

    impl StateArchive for UntouchableArchive {
        fn put(&self, _: &ConsensusState) {}

        fn get(&self, _: &Hash) -> Option<ConsensusState> {
            panic!("the archive was read");
        }

        fn retain(&self, _: &dyn Fn(u64) -> bool) {}
    }

    #[test]
    fn a_wrong_target_is_rejected_from_the_headers_before_any_replay() {
        let mut chain = Chain::from_genesis()
            .unwrap()
            .with_state_archive(Arc::new(UntouchableArchive))
            .with_state_retention(2, 4);
        let mut history = vec![chain.tip().clone()];
        for _ in 0..8 {
            let tip = chain.tip().clone();
            history.push(extend(&mut chain, &tip, 40));
        }
        let parent = &history[4];
        let timestamp = parent.tip_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        let (mut block, _) = mine_child(parent, timestamp, [41; 32], Vec::new(), None).unwrap();
        block.header.target = [0xff; 32];
        block.header.target[..3].copy_from_slice(&[0, 0, 0x0f]);
        while check_proof_of_work(&block.header).is_err() {
            block.header.nonce += 1;
        }

        assert_eq!(
            chain.submit(block, timestamp),
            Err(ConsensusError::Invalid("incorrect ASERT target"))
        );
    }

    fn archived_chain(archive: &Arc<MemoryArchive>) -> (Chain, Vec<ConsensusState>) {
        let mut chain = Chain::from_genesis()
            .unwrap()
            .with_state_archive(archive.clone())
            .with_state_retention(2, 4);
        let mut history = vec![chain.tip().clone()];
        for _ in 0..8 {
            let tip = chain.tip().clone();
            history.push(extend(&mut chain, &tip, 37));
        }
        (chain, history)
    }

    #[test]
    fn checkpoints_leave_memory_for_the_archive_and_still_serve_old_forks() {
        let archive = Arc::new(MemoryArchive::default());
        let (mut chain, history) = archived_chain(&archive);

        let kept = chain
            .states
            .values()
            .map(|state| state.height)
            .collect::<BTreeSet<_>>();
        assert_eq!(kept, BTreeSet::from([0, 5, 6, 7, 8]));
        assert_eq!(
            archive.0.lock().unwrap().keys().collect::<Vec<_>>(),
            [&history[4].tip]
        );
        for state in &history {
            assert_eq!(chain.state(&state.tip).unwrap().as_ref(), state);
        }

        let mut branch = history[4].clone();
        for _ in 0..5 {
            branch = extend(&mut chain, &branch, 38);
        }
        assert_eq!(chain.tip().tip, branch.tip);
        assert!(chain.deferred.is_empty());
        assert_eq!(chain.deferred_bytes, 0);
    }

    #[test]
    fn a_lost_or_damaged_checkpoint_only_means_a_longer_replay() {
        let archive = Arc::new(MemoryArchive::default());
        let (chain, history) = archived_chain(&archive);
        let checkpoint = history[4].tip;

        archive
            .0
            .lock()
            .unwrap()
            .get_mut(&checkpoint)
            .unwrap()
            .minted += 1;
        assert_eq!(chain.state(&checkpoint).unwrap().as_ref(), &history[4]);

        archive.0.lock().unwrap().clear();
        assert_eq!(chain.state(&checkpoint).unwrap().as_ref(), &history[4]);
    }

    #[test]
    fn a_block_without_work_is_rejected_before_the_parent_is_looked_at() {
        let mut chain = Chain::from_genesis().unwrap();
        let timestamp = chain.tip().tip_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        let (mut block, _) =
            mine_child(chain.tip(), timestamp, [34; 32], Vec::new(), None).unwrap();
        block.header.parent = Some([7; 32]);
        while block.header.hash() <= block.header.target {
            block.header.nonce += 1;
        }
        // An unknown parent would report itself first if the work were checked later.
        assert_eq!(
            chain.submit(block.clone(), timestamp),
            Err(ConsensusError::Invalid(
                "proof of work does not meet target"
            ))
        );
        block.header.target = [0xff; 32];
        assert_eq!(
            chain.submit(block, timestamp),
            Err(ConsensusError::Invalid(
                "proof of work does not meet target"
            ))
        );
    }

    #[test]
    fn disconnected_blocks_are_listed_oldest_first() {
        let mut chain = Chain::from_genesis().unwrap();
        let genesis = chain.tip().clone();
        let left_one = extend(&mut chain, &genesis, 35);
        let left_two = extend(&mut chain, &left_one, 35);
        assert!(chain.blocks_off_active_chain(&left_two.tip).is_empty());

        let right_one = extend(&mut chain, &genesis, 36);
        let right_two = extend(&mut chain, &right_one, 36);
        let right_three = extend(&mut chain, &right_two, 36);
        assert_eq!(chain.tip().tip, right_three.tip);
        let heights = chain
            .blocks_off_active_chain(&left_two.tip)
            .iter()
            .map(|block| block.header.height)
            .collect::<Vec<_>>();
        assert_eq!(heights, [1, 2]);
    }

    #[test]
    fn known_blocks_are_not_validated_again() {
        let mut chain = Chain::from_genesis().unwrap();
        let timestamp = chain.tip().tip_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        let (block, _) = mine_child(chain.tip(), timestamp, [33; 32], Vec::new(), None).unwrap();
        assert!(chain.submit(block.clone(), timestamp).unwrap());
        // `now = 0` would fail the timestamp check if the block were validated again.
        assert!(!chain.submit(block, 0).unwrap());
    }

    #[test]
    fn tracked_ticket_capacity_frees_slots_completing_at_the_next_height() {
        let mut state = Chain::from_genesis().unwrap().tip().clone();
        state.height = 100;
        for index in 0..MAX_TRACKED_TICKETS as u64 {
            let mut tracked = ticket(1_000, 10, 100);
            tracked.id[..8].copy_from_slice(&index.to_be_bytes());
            state.tickets.insert(tracked.id, tracked);
        }
        assert_eq!(tracked_ticket_capacity(&state).unwrap(), 0);

        let first = *state.tickets.keys().next().unwrap();
        let completing = state.tickets.get_mut(&first).unwrap();
        completing.included_height = 101 + 1 - completing.lifecycle_length();
        assert_eq!(tracked_ticket_capacity(&state).unwrap(), 1);
    }

    #[test]
    fn transaction_fee_split_gives_the_odd_unit_to_the_winner() {
        assert_eq!(split_transaction_fees(0), (0, 0));
        assert_eq!(split_transaction_fees(1), (0, 1));
        assert_eq!(split_transaction_fees(7), (3, 4));
    }

    #[test]
    fn ticket_fee_requires_known_inputs_that_cover_budget_and_change() {
        let point = OutPoint {
            transaction_id: [1; 32],
            output_index: 0,
        };
        let mut ticket = TicketTransaction {
            version: PROTOCOL_VERSION,
            inputs: vec![TicketInput {
                previous_output: point.clone(),
                public_key: [2; 32],
                signature: vec![0; 64],
            }],
            budget: 70,
            duration: 10,
            mining_public_key: [3; 32],
            lottery_seed: [4; 32],
            change: Some(Output {
                owner: [2; 32],
                value: 20,
            }),
        };
        let mut utxos = BTreeMap::new();
        assert_eq!(ticket_fee(&utxos, &ticket), None);
        utxos.insert(
            point,
            Output {
                owner: [2; 32],
                value: 100,
            },
        );
        assert_eq!(ticket_fee(&utxos, &ticket), Some(10));
        ticket.budget = 90;
        assert_eq!(ticket_fee(&utxos, &ticket), None);
    }

    #[test]
    fn networks_have_their_own_identity_and_genesis() {
        assert_eq!(chain_params(), &MAINNET);
        assert_eq!(MAINNET.name, "iuna-mainnet");
        assert_eq!(TESTNET.id, "iuna-testnet");
        let (mainnet, _) = pinned_genesis_for(&MAINNET).unwrap();
        let (testnet, _) = pinned_genesis_for(&TESTNET).unwrap();
        assert_eq!(testnet.header.network, TESTNET.id);
        assert_ne!(testnet.hash(), mainnet.hash());
        // A block of one network is no genesis of the other.
        assert!(validate_genesis_for(&TESTNET, &mainnet, u64::MAX).is_err());
        assert!(validate_genesis_for(&MAINNET, &testnet, u64::MAX).is_err());
        for network in Network::ALL {
            assert_eq!(network.as_str().parse::<Network>(), Ok(network));
            assert_eq!(network.params().name.parse::<Network>(), Ok(network));
            assert_eq!(network.params().network, network);
        }
        assert!("iuna-mainnet-candidate".parse::<Network>().is_err());
        assert_eq!(select_network(Network::Mainnet), Ok(()));
        assert!(select_network(Network::Testnet).is_err());
    }

    #[test]
    fn frozen_parameters_match_the_protocol() {
        assert_eq!(MAINNET.id, "iuna-mainnet-candidate");
        assert_eq!(UNITS_PER_IUNA, 100_000_000);
        assert_eq!(MAX_MONEY, 4_207_680_100_000_000);
        assert_eq!(HEARTBEAT_TARGET_INTERVAL_SECS, 60);
        assert_eq!(LEDGER_TARGET_INTERVAL_HEARTBEATS, 10);
        assert_eq!(MAX_HEARTBEAT_BLOCK_BYTES, 16 * 1024);
        assert_eq!(MAX_LEDGER_SIDECAR_BYTES, 512 * 1024);
        assert_eq!(MAX_TRACKED_TICKETS, 4_096);
        assert_eq!(MAX_TICKET_DURATION, 1_440);
    }

    #[test]
    fn parallel_nonce_workers_mine_a_valid_heartbeat() {
        let (_, genesis) = pinned_genesis().unwrap();
        let timestamp = genesis
            .tip_timestamp
            .saturating_add(HEARTBEAT_TARGET_INTERVAL_SECS);
        let (block, state) =
            mine_child_with_workers(&genesis, timestamp, [42; 32], Vec::new(), None, 4).unwrap();

        assert!(block.hash() <= block.header.target);
        assert_eq!(state.height, 1);
        assert_eq!(state.tip, block.hash());
    }

    #[test]
    fn pending_ledger_checks_match_applying_the_batch_to_a_copy() {
        let key = SigningKey::from_bytes(&GENESIS_SECRET);
        let point = OutPoint {
            transaction_id: [41; 32],
            output_index: 0,
        };
        let (_, mut state) = pinned_genesis().unwrap();
        state.utxos.insert(
            point.clone(),
            Output {
                owner: address_from_public_key(&key.verifying_key().to_bytes()),
                value: 1_000,
            },
        );
        let mut transaction = Transaction {
            version: PROTOCOL_VERSION,
            inputs: vec![Input::key(point, key.verifying_key().to_bytes())],
            outputs: vec![Output {
                owner: [42; 32],
                value: 900,
            }],
        };
        *transaction.inputs[0].signature_mut() = key
            .sign(&transaction.signing_digest(0, &[1_000]).unwrap())
            .to_bytes()
            .to_vec();
        let applied = |state: &ConsensusState, transactions: &[Transaction]| {
            apply_ledger_batch(&mut state.clone(), transactions, state.height)
        };
        let batch = [transaction.clone()];
        assert_eq!(validate_pending_transactions(&state, &batch), Ok(100));
        assert_eq!(applied(&state, &batch), Ok(100));

        let mut unknown = transaction.clone();
        unknown.inputs[0].previous_output.output_index = 1;
        assert_eq!(
            validate_pending_transactions(&state, &[unknown.clone()]),
            applied(&state, &[unknown])
        );

        let mut colliding = state.clone();
        colliding.utxos.insert(
            OutPoint {
                transaction_id: transaction.id(),
                output_index: 0,
            },
            Output {
                owner: [43; 32],
                value: 1,
            },
        );
        assert_eq!(
            validate_pending_transactions(&colliding, &batch),
            Err(ConsensusError::Invalid("duplicate transaction output ID"))
        );
        assert_eq!(
            applied(&colliding, &batch),
            validate_pending_transactions(&colliding, &batch)
        );
    }

    #[test]
    fn transaction_lists_require_strict_canonical_id_order() {
        assert!(ensure_canonical_order([[1; 32], [2; 32]], "order").is_ok());
        assert_eq!(
            ensure_canonical_order([[2; 32], [1; 32]], "order"),
            Err(ConsensusError::Invalid("order"))
        );
        assert_eq!(
            ensure_canonical_order([[1; 32], [1; 32]], "order"),
            Err(ConsensusError::Invalid("order"))
        );
    }

    #[test]
    fn expenditure_and_weight_distributions_are_exact() {
        for budget in [1, 2, 17, 1_000_001, MAX_MONEY] {
            for duration in [1, 2, 7, MAX_TICKET_DURATION] {
                let ticket = ticket(budget, duration, 10);
                let payout_sum = (0..ticket.lifecycle_length())
                    .map(|offset| ticket.payout_at(offset).unwrap())
                    .sum::<u64>();
                let weight_sum = (0..duration)
                    .map(|slot| ticket.weight_at(10 + TICKET_CONFIRMATIONS + slot).unwrap())
                    .sum::<u64>();
                assert_eq!(payout_sum, budget);
                assert_eq!(weight_sum, budget);
                assert_eq!(
                    ticket.remaining_after(ticket.lifecycle_length()).unwrap(),
                    0
                );
            }
        }
    }

    #[test]
    fn subsidy_respects_halvings_and_supply_cap() {
        assert_eq!(subsidy(0, GENESIS_REWARD).unwrap(), INITIAL_LEDGER_SUBSIDY);
        assert_eq!(
            subsidy(LEDGER_HALVING_INTERVAL - 1, GENESIS_REWARD).unwrap(),
            INITIAL_LEDGER_SUBSIDY
        );
        assert_eq!(
            subsidy(LEDGER_HALVING_INTERVAL, GENESIS_REWARD).unwrap(),
            INITIAL_LEDGER_SUBSIDY / 2
        );
        assert_eq!(
            subsidy(32 * LEDGER_HALVING_INTERVAL - 1, GENESIS_REWARD).unwrap(),
            2
        );
        assert_eq!(
            subsidy(32 * LEDGER_HALVING_INTERVAL, GENESIS_REWARD).unwrap(),
            1
        );
        assert_eq!(
            subsidy(33 * LEDGER_HALVING_INTERVAL, MAX_MONEY - 7).unwrap(),
            7
        );
        assert_eq!(subsidy(34 * LEDGER_HALVING_INTERVAL, MAX_MONEY).unwrap(), 0);
    }

    #[test]
    fn the_subsidy_schedule_issues_exactly_max_money() {
        let mut minted = GENESIS_REWARD;
        let mut ledger_blocks = 0;
        let mut last_reward = 0;
        loop {
            let reward = subsidy(ledger_blocks, minted).unwrap();
            if reward == 0 {
                break;
            }
            minted = minted.checked_add(reward).unwrap();
            ledger_blocks += 1;
            last_reward = reward;
        }
        assert_eq!(minted, MAX_MONEY);
        // 33 eras down to one unit, then one block that fills the rounding gap.
        assert_eq!(ledger_blocks, 33 * LEDGER_HALVING_INTERVAL + 1);
        assert_eq!(last_reward, 4_628_448);
    }

    #[test]
    fn ledger_inclusion_pays_the_halved_subsidy_from_the_boundary_block() {
        let (mut state, header, winner, _) = deadline_winner_fixture();
        let sidecar = fallback_sidecar(&winner);
        let block = HeartbeatBlock {
            header: HeartbeatHeader {
                candidate_hash: Some(sidecar.header.hash()),
                ..header
            },
            tickets: Vec::new(),
            sidecar: Some(sidecar),
        };
        state.minted = GENESIS_REWARD;
        for (ledger_blocks, expected) in [
            (LEDGER_HALVING_INTERVAL - 1, INITIAL_LEDGER_SUBSIDY),
            (LEDGER_HALVING_INTERVAL, INITIAL_LEDGER_SUBSIDY / 2),
        ] {
            state.ledger_blocks = ledger_blocks;
            let (after, payouts) = apply_ledger_stage(&state, &block).unwrap();
            assert_eq!(payouts.subsidy, expected);
            assert_eq!(after.ledger_blocks, ledger_blocks + 1);
            assert_eq!(after.minted, GENESIS_REWARD + expected);
            let owner = address_from_public_key(&winner.mining_public_key);
            assert_eq!(
                after
                    .utxos
                    .values()
                    .filter(|output| output.owner == owner)
                    .map(|output| output.value)
                    .collect::<Vec<_>>(),
                [expected]
            );
        }
    }

    #[test]
    fn capacity_price_rounds_up() {
        let duration = MAX_TICKET_DURATION;
        let expected = (INITIAL_LEDGER_SUBSIDY * (duration + 9))
            .div_ceil(LEDGER_TARGET_INTERVAL_HEARTBEATS * MAX_TRACKED_TICKETS as u64);
        assert_eq!(
            minimum_ticket_budget(duration, INITIAL_LEDGER_SUBSIDY).unwrap(),
            expected
        );
    }

    #[test]
    fn normalized_winner_comparison_is_exact() {
        let base = Winner {
            ticket_id: [2; 32],
            slot: 0,
            output: [0; 32],
            weight: 1,
            heartbeat: [3; 32],
            heartbeat_height: 1,
            parent_anchor: [4; 32],
            mining_public_key: [5; 32],
        };
        let mut left = base.clone();
        left.output[31] = 4;
        left.weight = 2;
        let mut right = base;
        right.ticket_id = [1; 32];
        right.output[31] = 6;
        right.weight = 2;
        assert_eq!(compare_winners(&left, &right), std::cmp::Ordering::Less);
    }

    #[test]
    fn block_work_is_exact_and_non_modular() {
        let work = block_work(&MAX_TARGET).unwrap();
        assert!(work > BigUint::zero());
        assert_eq!(
            block_work(&[0; 32]),
            Err(ConsensusError::Invalid("target out of range"))
        );
    }

    #[test]
    fn height_overflow_is_rejected_without_panicking() {
        let (_, mut state) = pinned_genesis().unwrap();
        state.height = u64::MAX;

        assert_eq!(expected_target(&state, 0), Err(ConsensusError::Arithmetic));
        assert_eq!(
            inclusion_winners(&state, 0),
            Err(ConsensusError::Arithmetic)
        );
        assert_eq!(
            mine_child(&state, state.tip_timestamp, [3; 32], Vec::new(), None),
            Err(ConsensusError::Arithmetic)
        );
    }

    #[test]
    fn mined_empty_chain_preserves_supply_and_chainwork() {
        let (genesis, genesis_state) = pinned_genesis().unwrap();
        assert_eq!(genesis.header.network, chain_params().id);
        assert_eq!(genesis_state.monetary_total().unwrap(), GENESIS_REWARD);
        let (_, child_state) = mine_child(
            &genesis_state,
            genesis.header.timestamp + HEARTBEAT_TARGET_INTERVAL_SECS,
            [43; 32],
            Vec::new(),
            None,
        )
        .unwrap();
        assert_eq!(child_state.height, 1);
        assert_eq!(child_state.minted, GENESIS_REWARD);
        assert_eq!(child_state.monetary_total().unwrap(), GENESIS_REWARD);
        assert!(child_state.chainwork > genesis_state.chainwork);
    }

    #[test]
    fn equal_work_keeps_tip_and_next_block_resolves_fork() {
        let mut chain = Chain::from_genesis().unwrap();
        let genesis = chain.tip().clone();
        let timestamp = chain_params().genesis_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        let (left, _) = mine_child(&genesis, timestamp, [2; 32], Vec::new(), None).unwrap();
        let (right, right_state) =
            mine_child(&genesis, timestamp, [3; 32], Vec::new(), None).unwrap();
        assert!(chain.submit(left.clone(), timestamp).unwrap());
        assert!(!chain.submit(right, timestamp).unwrap());
        assert_eq!(chain.tip().tip, left.hash());

        let (right_child, _) = mine_child(
            &right_state,
            timestamp + HEARTBEAT_TARGET_INTERVAL_SECS,
            [3; 32],
            Vec::new(),
            None,
        )
        .unwrap();
        assert!(
            chain
                .submit(right_child, timestamp + HEARTBEAT_TARGET_INTERVAL_SECS)
                .unwrap()
        );
        assert_eq!(chain.tip().height, 2);
        assert_eq!(chain.canonical_blocks().len(), 3);
    }

    #[test]
    fn signed_ticket_locks_budget_and_pays_inclusion_slice() {
        let (_, genesis) = pinned_genesis().unwrap();
        let signing_key = SigningKey::from_bytes(&GENESIS_SECRET);
        assert_eq!(signing_key.verifying_key().to_bytes(), GENESIS_MINER);
        let genesis_point = genesis.utxos.keys().next().unwrap().clone();
        let budget = minimum_ticket_budget(1, INITIAL_LEDGER_SUBSIDY).unwrap();
        let fee = 1;
        let mut ticket = TicketTransaction {
            version: PROTOCOL_VERSION,
            inputs: vec![TicketInput {
                previous_output: genesis_point,
                public_key: GENESIS_MINER,
                signature: Vec::new(),
            }],
            budget,
            duration: 1,
            mining_public_key: [9; 32],
            lottery_seed: [10; 32],
            change: Some(Output {
                owner: address_from_public_key(&GENESIS_MINER),
                value: GENESIS_REWARD - budget - fee,
            }),
        };
        ticket.inputs[0].signature = signing_key
            .sign(&ticket.signing_digest(0, &[GENESIS_REWARD]).unwrap())
            .to_bytes()
            .to_vec();
        let (_, state) = mine_child(
            &genesis,
            chain_params().genesis_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS,
            [11; 32],
            vec![ticket],
            None,
        )
        .unwrap();
        assert_eq!(state.tickets.len(), 1);
        let tracked = state.tickets.values().next().unwrap();
        assert_eq!(
            tracked.remaining_after(1).unwrap(),
            budget - tracked.payout_at(0).unwrap()
        );
        assert_eq!(state.monetary_total().unwrap(), state.minted);
    }

    #[test]
    fn pending_ticket_checks_match_applying_the_batch_to_a_copy() {
        let (_, genesis) = pinned_genesis().unwrap();
        let signing_key = SigningKey::from_bytes(&GENESIS_SECRET);
        let budget = minimum_ticket_budget(1, INITIAL_LEDGER_SUBSIDY).unwrap();
        let mut pending = TicketTransaction {
            version: PROTOCOL_VERSION,
            inputs: vec![TicketInput {
                previous_output: genesis.utxos.keys().next().unwrap().clone(),
                public_key: GENESIS_MINER,
                signature: Vec::new(),
            }],
            budget,
            duration: 1,
            mining_public_key: [9; 32],
            lottery_seed: [10; 32],
            change: Some(Output {
                owner: address_from_public_key(&GENESIS_MINER),
                value: GENESIS_REWARD - budget - 1,
            }),
        };
        pending.inputs[0].signature = signing_key
            .sign(&pending.signing_digest(0, &[GENESIS_REWARD]).unwrap())
            .to_bytes()
            .to_vec();
        let batch = [pending.clone()];
        let applied = |state: &ConsensusState| {
            let mut copy = state.clone();
            let mut payouts = PayoutBreakdown::default();
            let height = state.height + 1;
            apply_ticket_batch(&mut copy, height, &batch, &mut payouts)
                .map(|()| payouts.inclusion_fees)
        };
        assert_eq!(validate_pending_tickets(&genesis, &batch), Ok(1));
        assert_eq!(applied(&genesis), Ok(1));

        let mut change_taken = genesis.clone();
        change_taken.utxos.insert(
            OutPoint {
                transaction_id: pending.id(),
                output_index: 0,
            },
            Output {
                owner: [12; 32],
                value: 1,
            },
        );
        assert_eq!(
            validate_pending_tickets(&change_taken, &batch),
            Err(ConsensusError::Invalid("duplicate ticket change ID"))
        );
        assert_eq!(
            applied(&change_taken),
            validate_pending_tickets(&change_taken, &batch)
        );

        let mut ticket_tracked = genesis.clone();
        ticket_tracked
            .tickets
            .insert(pending.id(), ticket(MIN_TICKET_BUDGET, 1, 1));
        assert_eq!(
            validate_pending_tickets(&ticket_tracked, &batch),
            Err(ConsensusError::Invalid("duplicate tracked ticket ID"))
        );
        assert_eq!(
            applied(&ticket_tracked),
            validate_pending_tickets(&ticket_tracked, &batch)
        );
    }

    type Coin = (OutPoint, Amount);

    /// Genesis plus outputs of `values` owned by the genesis key, with `minted` raised to match.
    fn funded_genesis(values: &[Amount]) -> (ConsensusState, Vec<Coin>) {
        let (_, mut state) = pinned_genesis().unwrap();
        let owner = address_from_public_key(&GENESIS_MINER);
        let coins: Vec<Coin> = values
            .iter()
            .enumerate()
            .map(|(index, &value)| {
                let point = OutPoint {
                    transaction_id: [0xa0; 32],
                    output_index: index as u32,
                };
                state.utxos.insert(point.clone(), Output { owner, value });
                (point, value)
            })
            .collect();
        state.minted = state.monetary_total().unwrap();
        (state, coins)
    }

    fn coin_values(coins: &[Coin]) -> Vec<Amount> {
        coins.iter().map(|(_, value)| *value).collect()
    }

    /// A payment from `coins`, each signed by the genesis key over the values given there.
    fn signed_payment(coins: &[Coin], outputs: &[Amount]) -> Transaction {
        let key = SigningKey::from_bytes(&GENESIS_SECRET);
        let mut transaction = Transaction {
            version: PROTOCOL_VERSION,
            inputs: coins
                .iter()
                .map(|(point, _)| Input::key(point.clone(), GENESIS_MINER))
                .collect(),
            outputs: outputs
                .iter()
                .map(|&value| Output {
                    owner: [42; 32],
                    value,
                })
                .collect(),
        };
        let values = coin_values(coins);
        for index in 0..coins.len() {
            *transaction.inputs[index].signature_mut() = key
                .sign(&transaction.signing_digest(index, &values).unwrap())
                .to_bytes()
                .to_vec();
        }
        transaction
    }

    /// A ticket from `coins`, each signed by the genesis key over the values given there.
    fn signed_ticket(
        coins: &[Coin],
        budget: Amount,
        duration: u64,
        change: Option<Amount>,
        seed: u8,
    ) -> TicketTransaction {
        let key = SigningKey::from_bytes(&GENESIS_SECRET);
        let mut ticket = TicketTransaction {
            version: PROTOCOL_VERSION,
            inputs: coins
                .iter()
                .map(|(point, _)| TicketInput {
                    previous_output: point.clone(),
                    public_key: GENESIS_MINER,
                    signature: Vec::new(),
                })
                .collect(),
            budget,
            duration,
            mining_public_key: GENESIS_MINER,
            lottery_seed: [seed; 32],
            change: change.map(|value| Output {
                owner: address_from_public_key(&GENESIS_MINER),
                value,
            }),
        };
        let values = coin_values(coins);
        for index in 0..coins.len() {
            ticket.inputs[index].signature = key
                .sign(&ticket.signing_digest(index, &values).unwrap())
                .to_bytes()
                .to_vec();
        }
        ticket
    }

    fn from_hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&text[index..index + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn the_stratum_header_hashes_like_bitcoin_and_shows_in_display_order() {
        // Bitcoin's genesis header, so the byte order matches what mining hardware computes.
        let mut merkle_root = [0; 32];
        merkle_root.copy_from_slice(&from_hex(
            "3ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a",
        ));
        let header = stratum_header_from(
            1,
            &ZERO_HASH,
            &merkle_root,
            1_231_006_505,
            0x1d00_ffff,
            2_083_236_893,
        );
        assert_eq!(
            header.to_vec(),
            from_hex(
                "0100000000000000000000000000000000000000000000000000000000000000000000003ba3edfd\
                 7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a29ab5f49ffff001d1dac2b7c"
            )
        );
        let mut hash = sha256d(&header);
        hash.reverse();
        assert_eq!(
            hash.to_vec(),
            from_hex("000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f")
        );
        // A parent hash goes in reversed, as Bitcoin stores `hashPrevBlock`.
        let header = stratum_header_from(0, &hash, &ZERO_HASH, 0, 0, 0);
        let mut previous = hash;
        previous.reverse();
        assert_eq!(header[4..36], previous);
    }

    #[test]
    fn compact_targets_match_bitcoin_get_compact() {
        let target = |hex: &str| -> Hash { from_hex(hex).try_into().unwrap() };
        assert_eq!(
            compact_target(&target(
                "00000000ffff0000000000000000000000000000000000000000000000000000"
            )),
            0x1d00_ffff
        );
        // A mantissa with its top bit set would read as negative, so it moves one byte down.
        assert_eq!(
            compact_target(&target(
                "0000000080000000000000000000000000000000000000000000000000000000"
            )),
            0x1d00_8000
        );
        assert_eq!(
            compact_target(&target(
                "0000000000000000000000000000000000000000000000000000000000001234"
            )),
            0x0212_3400
        );
        assert_eq!(compact_target(&ZERO_HASH), 0);
        assert_eq!(compact_target(&[0xff; 32]), 0x2100_ffff);
    }

    #[test]
    fn stratum_fields_are_refused_before_activation_and_bounded_after() {
        let activation = chain_params().stratum_pow_height;
        let before = HeartbeatHeader {
            height: activation - 1,
            parent: Some([1; 32]),
            ..HeartbeatHeader::default()
        };
        assert_eq!(check_header_encoding(&before), Ok(()));
        let share = RewardShare {
            address: [3; 32],
            basis_points: 1,
        };
        for header in [
            HeartbeatHeader {
                block_version: 1,
                ..before.clone()
            },
            HeartbeatHeader {
                extranonce: 1,
                ..before.clone()
            },
            HeartbeatHeader {
                reward_split: vec![share],
                ..before.clone()
            },
        ] {
            assert_eq!(
                check_header_encoding(&header),
                Err(ConsensusError::Invalid(
                    "Stratum header fields before activation"
                ))
            );
            // These fields are not hashed before activation, which is why they must be empty.
            assert_eq!(header.hash(), before.hash());
        }

        let after = HeartbeatHeader {
            height: activation,
            block_version: u32::MAX,
            extranonce: u64::MAX,
            nonce: u64::from(u32::MAX),
            timestamp: u64::from(u32::MAX),
            reward_split: vec![share],
            ..before.clone()
        };
        assert_eq!(check_header_encoding(&after), Ok(()));
        for header in [
            HeartbeatHeader {
                nonce: 1 << 32,
                ..after.clone()
            },
            HeartbeatHeader {
                timestamp: 1 << 32,
                ..after.clone()
            },
            HeartbeatHeader {
                parent: None,
                ..after.clone()
            },
        ] {
            assert_eq!(
                check_header_encoding(&header),
                Err(ConsensusError::Invalid(
                    "header field does not fit the Stratum header"
                ))
            );
        }
        // Every field changes the hash after activation: the header and coinbase hold them all.
        let changed = [
            HeartbeatHeader {
                block_version: 7,
                ..after.clone()
            },
            HeartbeatHeader {
                extranonce: 7,
                ..after.clone()
            },
            HeartbeatHeader {
                reward_split: Vec::new(),
                ..after.clone()
            },
            HeartbeatHeader {
                miner_public_key: [9; 32],
                ..after.clone()
            },
            HeartbeatHeader {
                target: [9; 32],
                ..after.clone()
            },
            HeartbeatHeader {
                payout_commitment: [9; 32],
                ..after.clone()
            },
        ];
        for header in changed {
            assert_ne!(header.hash(), after.hash());
        }
    }

    #[test]
    fn reward_splits_have_one_encoding_and_never_exceed_the_payout() {
        let share = |address: u8, basis_points: u16| RewardShare {
            address: [address; 32],
            basis_points,
        };
        assert_eq!(check_reward_split(&[]), Ok(()));
        assert_eq!(
            check_reward_split(&[share(1, 4_000), share(2, 6_000)]),
            Ok(())
        );
        let full = (0..MAX_REWARD_SHARES as u8)
            .map(|address| share(address, 1))
            .collect::<Vec<_>>();
        assert_eq!(check_reward_split(&full), Ok(()));
        let too_many = (0..=MAX_REWARD_SHARES as u8)
            .map(|address| share(address, 1))
            .collect::<Vec<_>>();
        for invalid in [
            vec![share(1, 0)],
            vec![share(2, 1), share(1, 1)],
            vec![share(1, 1), share(1, 1)],
            vec![share(1, 5_000), share(2, 5_001)],
            too_many,
        ] {
            assert_eq!(
                check_reward_split(&invalid),
                Err(ConsensusError::Invalid("invalid reward split"))
            );
        }

        let miner = address_from_public_key(&[14; 32]);
        assert_eq!(
            heartbeat_payout_outputs(&[14; 32], &[], 10).unwrap(),
            [(
                0,
                Output {
                    owner: miner,
                    value: 10
                }
            )]
        );
        // Shares round down; the miner key keeps the rest, and zero outputs are left out.
        assert_eq!(
            heartbeat_payout_outputs(&[14; 32], &[share(1, 3_333), share(2, 1)], 10).unwrap(),
            [
                (
                    0,
                    Output {
                        owner: [1; 32],
                        value: 3
                    }
                ),
                (
                    2,
                    Output {
                        owner: miner,
                        value: 7
                    }
                ),
            ]
        );
        assert_eq!(
            heartbeat_payout_outputs(&[14; 32], &[share(1, 10_000)], u64::MAX).unwrap(),
            [(
                0,
                Output {
                    owner: [1; 32],
                    value: u64::MAX
                }
            )]
        );
    }

    #[test]
    fn a_split_stratum_block_pays_its_shares_and_the_rest_to_the_miner_key() {
        let minimum = minimum_ticket_budget(1, INITIAL_LEDGER_SUBSIDY).unwrap();
        let (mut state, coins) = funded_genesis(&[minimum + 1_000]);
        // Funded genesis stands in for a parent just below activation.
        state.height = chain_params().stratum_pow_height - 1;
        let ticket = signed_ticket(&coins, minimum, 1, None, 1);
        let shares = vec![RewardShare {
            address: [1; 32],
            basis_points: 9_750,
        }];
        let timestamp = state.tip_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        let mut block = child_template(
            &state,
            timestamp,
            [14; 32],
            shares.clone(),
            vec![ticket],
            None,
        )
        .unwrap();
        assert!(block.header.uses_stratum_pow());
        assert_eq!(block.header.block_version, STRATUM_BLOCK_VERSION);
        let never = AtomicBool::new(false);
        assert!(mine_nonce_with_workers(&mut block.header, 2, &never, None).unwrap());
        assert!(block.hash() <= block.header.target);
        let after = apply_block(&state, &block, timestamp).unwrap();

        let payouts = block_payouts(&state, &block).unwrap();
        let total = payouts.heartbeat_total().unwrap();
        assert!(total > 0);
        let id = heartbeat_payout_id(
            state.tip,
            block.header.height,
            [14; 32],
            &shares,
            None,
            &payouts,
        );
        let paid = |output_index| {
            after
                .utxos
                .get(&OutPoint {
                    transaction_id: id,
                    output_index,
                })
                .cloned()
        };
        let share = total * 9_750 / 10_000;
        assert_eq!(
            paid(0),
            Some(Output {
                owner: [1; 32],
                value: share
            })
        );
        assert_eq!(
            paid(1),
            Some(Output {
                owner: address_from_public_key(&[14; 32]),
                value: total - share
            })
        );

        // The split is part of the work: without it the header no longer meets its target, and
        // even a block that did would commit to other payouts.
        let mut stripped = block.clone();
        stripped.header.reward_split.clear();
        assert_ne!(stripped.hash(), block.hash());
        let mut over = block.clone();
        over.header.reward_split[0].basis_points = 10_001;
        assert_eq!(
            apply_block(&state, &over, timestamp),
            Err(ConsensusError::Invalid("invalid reward split"))
        );
    }

    fn by_id<T>(mut items: Vec<T>, id: impl Fn(&T) -> Hash) -> Vec<T> {
        items.sort_by_key(|item| id(item));
        items
    }

    #[test]
    fn ledger_batches_reject_double_spends_inflation_and_bad_shapes() {
        let (state, coins) = funded_genesis(&[1_000, 500]);
        let coin = &coins[0..1];
        let unknown = [(
            OutPoint {
                transaction_id: [0xb0; 32],
                output_index: 0,
            },
            1_000,
        )];
        let first = signed_payment(coin, &[900]);
        let spends_first = signed_payment(
            &[(
                OutPoint {
                    transaction_id: first.id(),
                    output_index: 0,
                },
                900,
            )],
            &[800],
        );
        let mut wrong_version = first.clone();
        wrong_version.version += 1;
        let cases: Vec<(&str, Vec<Transaction>, Result<Amount>)> = vec![
            ("fee", vec![first.clone()], Ok(100)),
            ("exact spend", vec![signed_payment(coin, &[1_000])], Ok(0)),
            (
                "two inputs",
                vec![signed_payment(&coins, &[1_400])],
                Ok(100),
            ),
            (
                "inflation",
                vec![signed_payment(coin, &[1_001])],
                Err(ConsensusError::Invalid("transaction creates value")),
            ),
            (
                "zero output",
                vec![signed_payment(coin, &[900, 0])],
                Err(ConsensusError::Invalid("zero-valued transaction output")),
            ),
            (
                "no outputs",
                vec![signed_payment(coin, &[])],
                Err(ConsensusError::Invalid("invalid transaction shape")),
            ),
            (
                "no inputs",
                vec![signed_payment(&[], &[1])],
                Err(ConsensusError::Invalid("invalid transaction shape")),
            ),
            (
                "wrong version",
                vec![wrong_version],
                Err(ConsensusError::Invalid("invalid transaction shape")),
            ),
            (
                "unknown input",
                vec![signed_payment(&unknown, &[900])],
                Err(ConsensusError::Invalid("missing Ledger input")),
            ),
            (
                "same input twice in one transaction",
                vec![signed_payment(
                    &[coins[0].clone(), coins[0].clone()],
                    &[1_500],
                )],
                Err(ConsensusError::Invalid("duplicate input in Ledger batch")),
            ),
            (
                "double spend across the batch",
                by_id(
                    vec![first.clone(), signed_payment(coin, &[800])],
                    Transaction::id,
                ),
                Err(ConsensusError::Invalid("duplicate input in Ledger batch")),
            ),
            (
                "spends an output created in the same batch",
                by_id(vec![first, spends_first], Transaction::id),
                Err(ConsensusError::Invalid("missing Ledger input")),
            ),
        ];
        for (name, batch, expected) in cases {
            assert_eq!(
                validate_pending_transactions(&state, &batch),
                expected,
                "{name}"
            );
            assert_eq!(
                apply_ledger_batch(&mut state.clone(), &batch, state.height),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    fn ticket_batches_enforce_budget_fee_duration_and_inputs() {
        let minimum = minimum_ticket_budget(1, INITIAL_LEDGER_SUBSIDY).unwrap();
        let longest = minimum_ticket_budget(MAX_TICKET_DURATION, INITIAL_LEDGER_SUBSIDY).unwrap();
        let value = longest + 1_000;
        let (state, coins) = funded_genesis(&[value, value]);
        let coin = &coins[0..1];
        let other_key = SigningKey::from_bytes(&[7; 32]);
        let with = |change: Option<Amount>| signed_ticket(coin, minimum, 1, change, 1);
        let mut empty = with(None);
        empty.inputs.clear();
        let mut wrong_version = with(None);
        wrong_version.version += 1;
        let mut foreign = with(None);
        foreign.inputs[0].public_key = other_key.verifying_key().to_bytes();
        let first = with(Some(value - minimum - 1));
        let spends_change = signed_ticket(
            &[(
                OutPoint {
                    transaction_id: first.id(),
                    output_index: 0,
                },
                value - minimum - 1,
            )],
            minimum,
            1,
            None,
            2,
        );
        let unknown = [(
            OutPoint {
                transaction_id: [0xb0; 32],
                output_index: 0,
            },
            value,
        )];
        let cases: Vec<(&str, Vec<TicketTransaction>, Result<Amount>)> = vec![
            ("minimum budget, fee 1", vec![first.clone()], Ok(1)),
            ("no change", vec![with(None)], Ok(value - minimum)),
            (
                "longest duration",
                vec![signed_ticket(coin, longest, MAX_TICKET_DURATION, None, 1)],
                Ok(value - longest),
            ),
            (
                "budget one unit short",
                vec![signed_ticket(coin, minimum - 1, 1, None, 1)],
                Err(ConsensusError::Invalid(
                    "ticket budget below consensus minimum",
                )),
            ),
            (
                "duration zero",
                vec![signed_ticket(coin, minimum, 0, None, 1)],
                Err(ConsensusError::Invalid("ticket duration out of range")),
            ),
            (
                "duration past the maximum",
                vec![signed_ticket(
                    coin,
                    longest,
                    MAX_TICKET_DURATION + 1,
                    None,
                    1,
                )],
                Err(ConsensusError::Invalid("ticket duration out of range")),
            ),
            (
                "zero change",
                vec![with(Some(0))],
                Err(ConsensusError::Invalid("zero-valued ticket change")),
            ),
            (
                "zero fee",
                vec![with(Some(value - minimum))],
                Err(ConsensusError::Invalid(
                    "ticket inclusion fee must be positive",
                )),
            ),
            (
                "change exceeds the inputs",
                vec![with(Some(value - minimum + 1))],
                Err(ConsensusError::Invalid(
                    "ticket inputs do not cover budget and change",
                )),
            ),
            (
                "no inputs",
                vec![empty],
                Err(ConsensusError::Invalid("invalid ticket shape")),
            ),
            (
                "wrong version",
                vec![wrong_version],
                Err(ConsensusError::Invalid("invalid ticket shape")),
            ),
            (
                "input owned by another key",
                vec![foreign],
                Err(ConsensusError::Invalid("ticket input owner mismatch")),
            ),
            (
                "unknown input",
                vec![signed_ticket(&unknown, minimum, 1, None, 1)],
                Err(ConsensusError::Invalid("missing ticket input")),
            ),
            (
                "double spend across the batch",
                by_id(
                    vec![with(None), signed_ticket(coin, minimum, 1, None, 2)],
                    TicketTransaction::id,
                ),
                Err(ConsensusError::Invalid("duplicate input in ticket batch")),
            ),
            (
                "spends change created in the same batch",
                by_id(vec![first, spends_change], TicketTransaction::id),
                Err(ConsensusError::Invalid("missing ticket input")),
            ),
        ];
        for (name, batch, expected) in cases {
            assert_eq!(validate_pending_tickets(&state, &batch), expected, "{name}");
            let mut payouts = PayoutBreakdown::default();
            assert_eq!(
                apply_ticket_batch(&mut state.clone(), state.height + 1, &batch, &mut payouts)
                    .map(|()| payouts.inclusion_fees),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    fn a_block_may_fill_the_ticket_cap_but_not_exceed_it() {
        let budget = minimum_ticket_budget(1, INITIAL_LEDGER_SUBSIDY).unwrap();
        let (mut state, coins) = funded_genesis(&[budget + 1, budget + 1]);
        for index in 0..MAX_TRACKED_TICKETS as u64 - 1 {
            // Long-lived and not yet active, so none completes or wins a lottery at height 1.
            let mut tracked = ticket(1_000, MAX_TICKET_DURATION, 0);
            tracked.id[..8].copy_from_slice(&index.to_be_bytes());
            state.tickets.insert(tracked.id, tracked);
        }
        state.minted = state.monetary_total().unwrap();
        let timestamp = state.tip_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS;
        let tickets: Vec<_> = coins
            .iter()
            .enumerate()
            .map(|(index, coin)| {
                signed_ticket(std::slice::from_ref(coin), budget, 1, None, index as u8)
            })
            .collect();

        let (_, filled) =
            mine_child(&state, timestamp, [11; 32], tickets[..1].to_vec(), None).unwrap();
        assert_eq!(filled.tickets.len(), MAX_TRACKED_TICKETS);

        assert_eq!(
            mine_child(
                &state,
                timestamp,
                [11; 32],
                by_id(tickets, TicketTransaction::id),
                None
            )
            .map(|_| ()),
            Err(ConsensusError::Invalid("tracked ticket cap exceeded"))
        );
    }

    #[test]
    fn signature_domains_separate_payments_from_tickets() {
        let point = OutPoint {
            transaction_id: [3; 32],
            output_index: 4,
        };
        let transaction = Transaction {
            version: PROTOCOL_VERSION,
            inputs: vec![Input::key(point.clone(), [5; 32])],
            outputs: vec![Output {
                owner: [6; 32],
                value: 7,
            }],
        };
        let ticket = TicketTransaction {
            version: PROTOCOL_VERSION,
            inputs: vec![TicketInput {
                previous_output: point,
                public_key: [5; 32],
                signature: Vec::new(),
            }],
            budget: 7,
            duration: 1,
            mining_public_key: [6; 32],
            lottery_seed: [8; 32],
            change: None,
        };
        assert_ne!(
            transaction.signing_digest(0, &[7]).unwrap(),
            ticket.signing_digest(0, &[7]).unwrap()
        );
    }

    #[test]
    fn shared_digest_prefix_matches_hashing_each_input_in_full() {
        let unsigned = b"unsigned transaction bytes";
        let values = [3, 1_000, u64::MAX];
        let digests = SigningDigests::new(
            b"IUNA-TX-SIGN-v1",
            SigningScope::network(),
            unsigned,
            &values,
        );
        for index in 0..values.len() {
            let mut full = Vec::new();
            put_bytes(&mut full, chain_params().id.as_bytes());
            full.extend_from_slice(&chain_params().genesis_hash);
            full.extend_from_slice(unsigned);
            for value in values {
                put_u64(&mut full, value);
            }
            put_u32(&mut full, index as u32);
            assert_eq!(
                digests.digest(index).unwrap(),
                tagged_hash(b"IUNA-TX-SIGN-v1", &full)
            );
        }
    }

    #[test]
    fn signatures_commit_to_the_network_and_the_spent_values() {
        let digest = |scope, values: &[Amount]| {
            signing_digest(b"IUNA-TX-SIGN-v1", scope, b"unsigned", values, 0).unwrap()
        };
        let scoped = digest(SigningScope::network(), &[100]);
        assert_ne!(scoped, digest(SigningScope::network(), &[10]));
        assert_ne!(
            scoped,
            digest(
                SigningScope {
                    network_id: "iuna-mainnet",
                    genesis_hash: &chain_params().genesis_hash,
                },
                &[100],
            )
        );
        assert_ne!(
            scoped,
            digest(
                SigningScope {
                    network_id: chain_params().id,
                    genesis_hash: &[0; 32],
                },
                &[100],
            )
        );
    }

    #[test]
    fn a_signature_over_a_wrong_input_value_is_rejected() {
        let (_, genesis) = pinned_genesis().unwrap();
        let signing_key = SigningKey::from_bytes(&GENESIS_SECRET);
        let point = genesis.utxos.keys().next().unwrap().clone();
        let mut transaction = Transaction {
            version: PROTOCOL_VERSION,
            inputs: vec![Input::key(point, GENESIS_MINER)],
            outputs: vec![Output {
                owner: [41; 32],
                value: 1,
            }],
        };
        let sign = |transaction: &mut Transaction, value| {
            *transaction.inputs[0].signature_mut() = signing_key
                .sign(&transaction.signing_digest(0, &[value]).unwrap())
                .to_bytes()
                .to_vec();
        };

        // A lying node reported 2, so the wallet would pay 1 as fee and lose the rest.
        sign(&mut transaction, 2);
        assert!(validate_pending_transaction(&genesis, &transaction).is_err());

        sign(&mut transaction, GENESIS_REWARD);
        assert!(validate_pending_transaction(&genesis, &transaction).is_ok());

        let mut raw_key_owner = genesis.clone();
        raw_key_owner.utxos.values_mut().next().unwrap().owner = GENESIS_MINER;
        assert_eq!(
            validate_pending_transaction(&raw_key_owner, &transaction),
            Err(ConsensusError::Invalid("Ledger input owner mismatch"))
        );
    }

    /// A state at height 9 whose only ticket wins the lotteries of both tracked Heartbeats. The
    /// older one has reached its deadline, so a block at height 10 must carry its empty fallback.
    fn deadline_winner_fixture() -> (ConsensusState, HeartbeatHeader, Winner, Winner) {
        let mut tracked = ticket(MIN_TICKET_BUDGET, 2, 1);
        let deadline_heartbeat = Heartbeat {
            height: 7,
            hash: [12; 32],
            parent_anchor: LEDGER_GENESIS_ANCHOR,
        };
        let younger_heartbeat = Heartbeat {
            height: 8,
            hash: [15; 32],
            parent_anchor: LEDGER_GENESIS_ANCHOR,
        };
        let mut state = ConsensusState {
            height: 9,
            tip: [13; 32],
            tip_timestamp: chain_params().genesis_timestamp + 90,
            tip_target: MAX_TARGET,
            genesis_timestamp: chain_params().genesis_timestamp,
            utxos: BTreeMap::new(),
            tickets: BTreeMap::new(),
            heartbeats: vec![deadline_heartbeat.clone(), younger_heartbeat.clone()],
            ledger_parent_anchor: LEDGER_GENESIS_ANCHOR,
            ledger_blocks: 0,
            minted: 0,
            chainwork: BigUint::zero(),
            recent_timestamps: vec![chain_params().genesis_timestamp + 90],
        };
        let (winner, younger_winner) = (0u32..10_000)
            .find_map(|seed| {
                tracked.lottery_seed[28..].copy_from_slice(&seed.to_be_bytes());
                state.tickets = BTreeMap::from([(tracked.id, tracked.clone())]);
                let winner = lottery_winners(&state, &deadline_heartbeat)
                    .unwrap()
                    .into_iter()
                    .next()?;
                let younger = lottery_winners(&state, &younger_heartbeat)
                    .unwrap()
                    .into_iter()
                    .next()?;
                Some((winner, younger))
            })
            .expect("one ticket wins two consecutive lotteries");
        let header = HeartbeatHeader {
            protocol_version: PROTOCOL_VERSION,
            network: chain_params().id.to_owned(),
            height: 10,
            parent: Some(state.tip),
            timestamp: chain_params().genesis_timestamp + 100,
            target: MAX_TARGET,
            nonce: 0,
            miner_public_key: [14; 32],
            tickets_root: merkle_root(&[]),
            candidate_hash: None,
            post_state_root: ZERO_HASH,
            payout_commitment: ZERO_HASH,
            ..HeartbeatHeader::default()
        };
        (state, header, winner, younger_winner)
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

    #[test]
    fn a_ticket_is_active_for_exactly_its_slots_and_pays_out_its_whole_budget() {
        let (included, duration, budget) = (100, 3, 1_000_003);
        let tracked = ticket(budget, duration, included);
        // Active in heartbeats H + 6 through H + K + 5, with slot T - (H + 6).
        assert_eq!(tracked.slot_at(included), None);
        assert_eq!(tracked.slot_at(included + 5), None);
        assert_eq!(tracked.slot_at(included + 6), Some(0));
        assert_eq!(tracked.slot_at(included + duration + 5), Some(duration - 1));
        assert_eq!(tracked.slot_at(included + duration + 6), None);
        let active = (0..included + 50)
            .filter(|&height| tracked.weight_at(height).is_some())
            .collect::<Vec<_>>();
        assert_eq!(
            active,
            (included + 6..=included + duration + 5).collect::<Vec<_>>()
        );
        let weight: Amount = active
            .iter()
            .map(|&height| tracked.weight_at(height).unwrap())
            .sum();
        assert_eq!(weight, budget);

        // Tracked and paid from H through H + K + 8, then removed with nothing left.
        let (_, mut state) = pinned_genesis().unwrap();
        state.tickets = BTreeMap::from([(tracked.id, tracked.clone())]);
        let mut paid = 0;
        for height in included..=included + duration + 8 {
            assert!(state.tickets.contains_key(&tracked.id), "height {height}");
            let mut payouts = PayoutBreakdown::default();
            apply_lifecycle_payouts(&mut state, height, &mut payouts).unwrap();
            assert!(payouts.expenditure > 0, "height {height}");
            paid += payouts.expenditure;
        }
        assert!(state.tickets.is_empty());
        assert_eq!(paid, budget);
    }

    #[test]
    fn winners_stay_includable_for_three_heartbeats_under_the_same_anchor() {
        let (state, header, winner, younger) = deadline_winner_fixture();
        let block_at = |height: u64, sidecar: Option<Sidecar>| HeartbeatBlock {
            header: HeartbeatHeader {
                height,
                candidate_hash: sidecar.as_ref().map(|sidecar| sidecar.header.hash()),
                ..header.clone()
            },
            tickets: Vec::new(),
            sidecar,
        };

        // Lottery heartbeats 7 and 8: at height 10 both are open and 7 is at its deadline.
        let at_ten = inclusion_winners(&state, 10).unwrap();
        assert_eq!(at_ten.required.as_ref(), Some(&winner));
        assert_eq!(at_ten.available, [winner.clone(), younger.clone()]);

        // One block later heartbeat 7 is past T + 3, and 8 is the one at its deadline.
        let mut later = state.clone();
        later.height = 10;
        let at_eleven = inclusion_winners(&later, 11).unwrap();
        assert_eq!(at_eleven.required.as_ref(), Some(&younger));
        assert_eq!(at_eleven.available, std::slice::from_ref(&younger));
        assert_eq!(
            validate_sidecar_selection(&later, &block_at(11, Some(fallback_sidecar(&winner)))),
            Err(ConsensusError::Invalid(
                "candidate does not reference an eligible winner"
            ))
        );

        // A Ledger block moves the anchor, so no earlier winner can be included any more.
        let mut moved = state.clone();
        moved.ledger_parent_anchor = [99; 32];
        let after_move = inclusion_winners(&moved, 10).unwrap();
        assert_eq!(after_move.required, None);
        assert!(after_move.available.is_empty());
        assert_eq!(
            validate_sidecar_selection(&moved, &block_at(10, None)),
            Ok(None)
        );

        // Before its deadline a winner needs a signed, non-empty candidate.
        let mut early = state.clone();
        early.heartbeats.retain(|heartbeat| heartbeat.height == 8);
        let before_deadline = inclusion_winners(&early, 10).unwrap();
        assert_eq!(before_deadline.required, None);
        assert_eq!(before_deadline.available, std::slice::from_ref(&younger));
        assert_eq!(
            validate_sidecar_selection(&early, &block_at(10, None)),
            Ok(None)
        );
        assert_eq!(
            validate_sidecar_selection(&early, &block_at(10, Some(fallback_sidecar(&younger)))),
            Err(ConsensusError::Invalid(
                "pre-deadline candidate must contain transactions"
            ))
        );

        // The pool refuses signed candidates while a deadline fallback is due.
        let key = SigningKey::from_bytes(&GENESIS_SECRET);
        let mut signed_state = state.clone();
        for tracked in signed_state.tickets.values_mut() {
            tracked.mining_public_key = GENESIS_MINER;
        }
        let mut signed = fallback_sidecar(&younger);
        assert_eq!(
            validate_pending_candidate(&signed_state, &signed),
            Err(ConsensusError::Invalid(
                "signed Ledger candidate must contain transactions"
            ))
        );
        let coin = OutPoint {
            transaction_id: [1; 32],
            output_index: 0,
        };
        signed.transactions = vec![signed_payment(&[(coin, 1_000)], &[900])];
        signed.header.signature = key
            .sign(&signed.header.signing_digest())
            .to_bytes()
            .to_vec();
        assert_eq!(
            validate_pending_candidate(&signed_state, &signed),
            Err(ConsensusError::Invalid(
                "deadline accepts only the canonical empty fallback"
            ))
        );
    }

    /// Mines the next block, carrying the mandatory deadline fallback whenever one is due.
    fn mine_next(
        parent: &ConsensusState,
        miner: u8,
        tickets: Vec<TicketTransaction>,
    ) -> (HeartbeatBlock, ConsensusState) {
        let required = inclusion_winners(parent, parent.height + 1)
            .unwrap()
            .required;
        mine_child(
            parent,
            parent.tip_timestamp + HEARTBEAT_TARGET_INTERVAL_SECS,
            [miner; 32],
            tickets,
            required.as_ref().map(fallback_sidecar),
        )
        .unwrap()
    }

    #[test]
    fn a_reorg_across_a_ledger_block_restores_the_heavier_branch_exactly() {
        let (_, genesis) = pinned_genesis().unwrap();
        let duration = 100;
        let budget = minimum_ticket_budget(duration, INITIAL_LEDGER_SUBSIDY).unwrap();
        let genesis_coin = genesis.utxos.keys().next().unwrap().clone();
        let first_ticket = signed_ticket(
            &[(genesis_coin, GENESIS_REWARD)],
            budget,
            duration,
            Some(GENESIS_REWARD - budget - 1),
            1,
        );

        // Branch A: the ticket, then empty blocks until its first deadline fallback.
        let mut a_blocks = Vec::new();
        let mut a_states = vec![genesis.clone()];
        let mut tickets = vec![first_ticket];
        let spending_ticket = loop {
            let parent = a_states.last().unwrap();
            let height = parent.height + 1;
            let required = inclusion_winners(parent, height).unwrap().required;
            let mut block_tickets = std::mem::take(&mut tickets);
            if let Some(winner) = &required {
                // A ticket in the Ledger block's own Heartbeat spends the new subsidy output.
                let sidecar = fallback_sidecar(winner);
                let reward = subsidy(parent.ledger_blocks, parent.minted).unwrap();
                let settlement = ledger_settlement_id(
                    parent.tip,
                    height,
                    sidecar.header.hash(),
                    winner.ticket_id,
                    [1; 32],
                    &PayoutBreakdown {
                        subsidy: reward,
                        ..PayoutBreakdown::default()
                    },
                );
                let subsidy_output = OutPoint {
                    transaction_id: settlement,
                    output_index: 0,
                };
                let spending = signed_ticket(
                    &[(subsidy_output.clone(), reward)],
                    budget,
                    duration,
                    Some(reward - budget - 1),
                    2,
                );
                let spending_id = spending.id();
                block_tickets.push(spending);
                let (block, state) = mine_next(parent, 1, block_tickets);
                assert_eq!(state.ledger_blocks, 1);
                assert_eq!(state.tickets.len(), 2);
                assert!(!state.utxos.contains_key(&subsidy_output));
                a_blocks.push(block);
                a_states.push(state);
                break spending_id;
            }
            let (block, state) = mine_next(parent, 1, block_tickets);
            a_blocks.push(block);
            a_states.push(state);
            assert!(a_states.len() < 200, "the ticket never reached a deadline");
        };
        let ledger_height = a_states.last().unwrap().height;
        // Two more blocks on A, so the switch has to undo more than the Ledger block.
        for _ in 0..2 {
            let (block, state) = mine_next(a_states.last().unwrap(), 1, Vec::new());
            a_blocks.push(block);
            a_states.push(state);
        }

        // Branch B forks before the lottery heartbeat behind that Ledger block, one block longer.
        let fork = (ledger_height - WINNER_WINDOW - 1) as usize;
        let mut b_blocks = Vec::new();
        let mut b_tip = a_states[fork].clone();
        while b_tip.height <= a_states.last().unwrap().height {
            let (block, state) = mine_next(&b_tip, 2, Vec::new());
            b_blocks.push(block);
            b_tip = state;
        }

        let mut chain = Chain::from_genesis().unwrap().with_state_retention(2, 4);
        for block in a_blocks.iter().chain(&b_blocks[..b_blocks.len() - 1]) {
            let now = block.header.timestamp;
            chain.submit(block.clone(), now).unwrap();
        }
        assert_eq!(chain.tip(), a_states.last().unwrap());
        let last = b_blocks.last().unwrap().clone();
        let now = last.header.timestamp;
        chain.submit(last, now).unwrap();
        assert_eq!(chain.tip(), &b_tip);
        assert_ne!(
            chain.tip().ledger_parent_anchor,
            a_states.last().unwrap().ledger_parent_anchor
        );
        // The ticket bought with branch A's subsidy is gone with it.
        assert!(
            a_states
                .last()
                .unwrap()
                .tickets
                .contains_key(&spending_ticket)
        );
        assert!(!chain.tip().tickets.contains_key(&spending_ticket));
    }

    #[test]
    fn deadline_winner_requires_the_exact_fallback_sidecar() {
        let (state, header, winner, younger_winner) = deadline_winner_fixture();
        let missing = HeartbeatBlock {
            header: header.clone(),
            tickets: Vec::new(),
            sidecar: None,
        };
        assert_eq!(
            validate_sidecar_selection(&state, &missing),
            Err(ConsensusError::Invalid(
                "deadline winner requires a sidecar"
            ))
        );

        let younger_sidecar = fallback_sidecar(&younger_winner);
        let mut younger_header = header.clone();
        younger_header.candidate_hash = Some(younger_sidecar.header.hash());
        let wrong_winner = HeartbeatBlock {
            header: younger_header,
            tickets: Vec::new(),
            sidecar: Some(younger_sidecar),
        };
        assert_eq!(
            validate_sidecar_selection(&state, &wrong_winner),
            Err(ConsensusError::Invalid(
                "candidate does not use mandatory deadline winner"
            ))
        );

        let sidecar = fallback_sidecar(&winner);
        let mut included_header = header;
        included_header.candidate_hash = Some(sidecar.header.hash());
        let included = HeartbeatBlock {
            header: included_header,
            tickets: Vec::new(),
            sidecar: Some(sidecar),
        };
        assert_eq!(
            validate_sidecar_selection(&state, &included),
            Ok(Some(winner))
        );

        let mut signed_fallback = included;
        let sidecar = signed_fallback.sidecar.as_mut().unwrap();
        sidecar.header.signature = vec![0; 64];
        signed_fallback.header.candidate_hash = Some(sidecar.header.hash());
        assert_eq!(
            validate_sidecar_selection(&state, &signed_fallback),
            Err(ConsensusError::Invalid(
                "deadline fallback must be empty and unsigned"
            ))
        );
    }

    #[test]
    fn nonempty_candidate_requires_the_winning_ticket_signature_before_deadline() {
        let candidate_key = SigningKey::from_bytes(&[27; 32]);
        let spending_key = SigningKey::from_bytes(&GENESIS_SECRET);
        let point = OutPoint {
            transaction_id: [31; 32],
            output_index: 0,
        };
        let mut transaction = Transaction {
            version: PROTOCOL_VERSION,
            inputs: vec![Input::key(
                point.clone(),
                spending_key.verifying_key().to_bytes(),
            )],
            outputs: vec![Output {
                owner: [32; 32],
                value: 900,
            }],
        };
        *transaction.inputs[0].signature_mut() = spending_key
            .sign(&transaction.signing_digest(0, &[1_000]).unwrap())
            .to_bytes()
            .to_vec();

        let lottery_heartbeat = Heartbeat {
            height: 7,
            hash: [33; 32],
            parent_anchor: LEDGER_GENESIS_ANCHOR,
        };
        let mut tracked = ticket(MIN_TICKET_BUDGET, 2, 1);
        tracked.mining_public_key = candidate_key.verifying_key().to_bytes();
        let mut state = ConsensusState {
            height: 8,
            tip: [34; 32],
            tip_timestamp: chain_params().genesis_timestamp + 80,
            tip_target: MAX_TARGET,
            genesis_timestamp: chain_params().genesis_timestamp,
            utxos: BTreeMap::from([(
                point,
                Output {
                    owner: address_from_public_key(&spending_key.verifying_key().to_bytes()),
                    value: 1_000,
                },
            )]),
            tickets: BTreeMap::new(),
            heartbeats: vec![lottery_heartbeat.clone()],
            ledger_parent_anchor: LEDGER_GENESIS_ANCHOR,
            ledger_blocks: 0,
            minted: 1_000 + tracked.budget,
            chainwork: BigUint::zero(),
            recent_timestamps: vec![chain_params().genesis_timestamp + 80],
        };
        let winner = (0u32..10_000)
            .find_map(|seed| {
                tracked.lottery_seed[28..].copy_from_slice(&seed.to_be_bytes());
                state.tickets = BTreeMap::from([(tracked.id, tracked.clone())]);
                lottery_winners(&state, &lottery_heartbeat)
                    .unwrap()
                    .into_iter()
                    .next()
            })
            .expect("the ticket should win a pre-deadline lottery");
        let mut sidecar = Sidecar {
            header: CandidateHeader {
                version: PROTOCOL_VERSION,
                lottery_heartbeat: winner.heartbeat,
                lottery_height: winner.heartbeat_height,
                parent_anchor: winner.parent_anchor,
                ticket_id: winner.ticket_id,
                slot: winner.slot,
                lottery_output: winner.output,
                transactions_root: merkle_root(&[transaction.id()]),
                signature: Vec::new(),
            },
            transactions: vec![transaction],
        };

        assert!(validate_pending_candidate(&state, &sidecar).is_err());
        sidecar.header.signature = candidate_key
            .sign(&sidecar.header.signing_digest())
            .to_bytes()
            .to_vec();
        assert_eq!(validate_pending_candidate(&state, &sidecar), Ok(100));

        sidecar.header.signature[0] ^= 1;
        assert!(validate_pending_candidate(&state, &sidecar).is_err());

        // A candidate no tracked ticket signed is refused before the winners are computed.
        let unreached = || -> Result<InclusionWinners> { panic!("winners were computed") };
        assert_eq!(
            validate_pending_candidate_with(&state, &sidecar, unreached),
            Err(ConsensusError::Invalid("invalid Ed25519 signature"))
        );
        let mut untracked = sidecar.clone();
        untracked.header.ticket_id = [99; 32];
        assert_eq!(
            validate_pending_candidate_with(&state, &untracked, unreached),
            Err(ConsensusError::Invalid(
                "candidate does not reference an eligible winner"
            ))
        );
    }

    struct HtlcSpend {
        recipient: SigningKey,
        refund: SigningKey,
        preimage: Hash,
        condition: HtlcCondition,
        point: OutPoint,
    }

    impl HtlcSpend {
        fn new(timeout_height: u64) -> Self {
            let recipient = SigningKey::from_bytes(&[51; 32]);
            let refund = SigningKey::from_bytes(&[52; 32]);
            let preimage = [53; 32];
            Self {
                condition: HtlcCondition {
                    payment_hash: Sha256::digest(preimage).into(),
                    recipient: KeyRef::ed25519(recipient.verifying_key().to_bytes()),
                    refund: KeyRef::ed25519(refund.verifying_key().to_bytes()),
                    timeout_height,
                },
                recipient,
                refund,
                preimage,
                point: OutPoint {
                    transaction_id: [54; 32],
                    output_index: 0,
                },
            }
        }

        /// The genesis state at `height` with the HTLC output worth 1,000.
        fn state(&self, height: u64) -> ConsensusState {
            let (_, mut state) = pinned_genesis().unwrap();
            state.height = height;
            state.utxos.insert(
                self.point.clone(),
                Output {
                    owner: Condition::Htlc(self.condition.clone()).address(),
                    value: 1_000,
                },
            );
            state
        }

        fn spend(&self, witness: Witness, signer: &SigningKey) -> Transaction {
            let mut transaction = Transaction {
                version: TRANSACTION_VERSION,
                inputs: vec![Input {
                    previous_output: self.point.clone(),
                    condition: Condition::Htlc(self.condition.clone()),
                    witness,
                }],
                outputs: vec![Output {
                    owner: [55; 32],
                    value: 900,
                }],
            };
            *transaction.inputs[0].signature_mut() = signer
                .sign(&transaction.signing_digest(0, &[1_000]).unwrap())
                .to_bytes()
                .to_vec();
            transaction
        }

        fn claim(&self, preimage: Hash) -> Transaction {
            let witness = Witness::HtlcClaim {
                preimage,
                signature: Vec::new(),
            };
            self.spend(witness, &self.recipient)
        }

        fn refund(&self) -> Transaction {
            let witness = Witness::HtlcRefund {
                signature: Vec::new(),
            };
            self.spend(witness, &self.refund)
        }
    }

    #[test]
    fn the_htlc_hash_is_plain_sha256_like_bitcoin_op_sha256() {
        // SHA256 of 32 zero bytes, as Bitcoin's OP_SHA256 computes it: no domain tag, so a
        // Bitcoin HTLC and an IUNA HTLC can share one payment hash.
        let mut htlc = HtlcSpend::new(1_000);
        htlc.preimage = [0; 32];
        htlc.condition.payment_hash = [
            0x66, 0x68, 0x7a, 0xad, 0xf8, 0x62, 0xbd, 0x77, 0x6c, 0x8f, 0xc1, 0x8b, 0x8e, 0x9f,
            0x8e, 0x20, 0x08, 0x97, 0x14, 0x85, 0x6e, 0xe2, 0x33, 0xb3, 0x90, 0x2a, 0x59, 0x1d,
            0x0d, 0x5f, 0x29, 0x25,
        ];
        assert_eq!(
            validate_pending_transaction(&htlc.state(10), &htlc.claim(htlc.preimage)),
            Ok(100)
        );
    }

    #[test]
    fn an_htlc_is_claimed_with_its_preimage_and_the_recipient_key() {
        let htlc = HtlcSpend::new(1_000);
        let state = htlc.state(10);
        assert_eq!(
            validate_pending_transaction(&state, &htlc.claim(htlc.preimage)),
            Ok(100)
        );
        assert_eq!(
            validate_pending_transaction(&state, &htlc.claim([0; 32])),
            Err(ConsensusError::Invalid(
                "HTLC preimage does not match its hash"
            ))
        );
        let by_refund_key = htlc.spend(
            Witness::HtlcClaim {
                preimage: htlc.preimage,
                signature: Vec::new(),
            },
            &htlc.refund,
        );
        assert_eq!(
            validate_pending_transaction(&state, &by_refund_key),
            Err(ConsensusError::Invalid("invalid Ed25519 signature"))
        );
        let mut changed_output = htlc.claim(htlc.preimage);
        changed_output.outputs[0].owner = [56; 32];
        assert_eq!(
            validate_pending_transaction(&state, &changed_output),
            Err(ConsensusError::Invalid("invalid Ed25519 signature"))
        );
    }

    #[test]
    fn an_htlc_refund_is_valid_from_its_timeout_height_on() {
        let htlc = HtlcSpend::new(20);
        let refund = htlc.refund();
        assert_eq!(
            validate_pending_transaction(&htlc.state(19), &refund),
            Err(ConsensusError::Invalid("HTLC refund before its timeout"))
        );
        assert_eq!(
            validate_pending_transaction(&htlc.state(20), &refund),
            Ok(100)
        );
        assert_eq!(
            validate_pending_transaction(&htlc.state(21), &refund),
            Ok(100)
        );
        // A candidate for an older lottery checks against its own height, not the tip's.
        assert_eq!(
            validate_pending_transactions_at(&htlc.state(21), std::slice::from_ref(&refund), 19),
            Err(ConsensusError::Invalid("HTLC refund before its timeout"))
        );
        let by_recipient = htlc.spend(
            Witness::HtlcRefund {
                signature: Vec::new(),
            },
            &htlc.recipient,
        );
        assert_eq!(
            validate_pending_transaction(&htlc.state(20), &by_recipient),
            Err(ConsensusError::Invalid("invalid Ed25519 signature"))
        );
    }

    #[test]
    fn a_signature_for_one_htlc_branch_does_not_authorize_the_other() {
        // With one key on both sides, a relayer could otherwise turn a claim into a refund after
        // the timeout and so change the transaction ID without the signer.
        let mut htlc = HtlcSpend::new(20);
        htlc.refund = htlc.recipient.clone();
        htlc.condition.refund = htlc.condition.recipient.clone();
        let state = htlc.state(30);
        let claim = htlc.claim(htlc.preimage);
        assert_eq!(validate_pending_transaction(&state, &claim), Ok(100));
        let mut swapped = claim;
        swapped.inputs[0].witness = Witness::HtlcRefund {
            signature: swapped.inputs[0].signature().to_vec(),
        };
        assert_eq!(
            validate_pending_transaction(&state, &swapped),
            Err(ConsensusError::Invalid("invalid Ed25519 signature"))
        );
    }

    #[test]
    fn an_htlc_input_must_reveal_the_committed_condition_and_a_matching_witness() {
        let htlc = HtlcSpend::new(20);
        let state = htlc.state(30);

        let mut other_timeout = htlc.refund();
        let Condition::Htlc(condition) = &mut other_timeout.inputs[0].condition else {
            unreachable!()
        };
        condition.timeout_height = 0;
        assert_eq!(
            validate_pending_transaction(&state, &other_timeout),
            Err(ConsensusError::Invalid("Ledger input owner mismatch"))
        );

        let key_witness = htlc.spend(
            Witness::Key {
                signature: Vec::new(),
            },
            &htlc.recipient,
        );
        assert_eq!(
            validate_pending_transaction(&state, &key_witness),
            Err(ConsensusError::Invalid(
                "input witness does not match its condition"
            ))
        );

        let key = KeyRef::ed25519(htlc.recipient.verifying_key().to_bytes());
        let mut key_state = state.clone();
        key_state.utxos.insert(
            htlc.point.clone(),
            Output {
                owner: Condition::Key(key.clone()).address(),
                value: 1_000,
            },
        );
        let mut claim_on_key = htlc.claim(htlc.preimage);
        claim_on_key.inputs[0].condition = Condition::Key(key);
        assert_eq!(
            validate_pending_transaction(&key_state, &claim_on_key),
            Err(ConsensusError::Invalid(
                "input witness does not match its condition"
            ))
        );
    }

    #[test]
    fn keys_of_an_unknown_scheme_cannot_sign() {
        let mut htlc = HtlcSpend::new(20);
        htlc.condition.recipient.scheme = 1;
        let state = htlc.state(30);
        assert_eq!(
            validate_pending_transaction(&state, &htlc.claim(htlc.preimage)),
            Err(ConsensusError::Invalid("unknown signature scheme"))
        );
        // The refund branch names a known scheme and stays spendable.
        assert_eq!(
            validate_pending_transaction(&state, &htlc.refund()),
            Ok(100)
        );
    }

    #[test]
    fn version_4_transactions_are_valid_from_the_activation_height_on() {
        let activation = chain_params().transaction_v4_height;
        let key = SigningKey::from_bytes(&GENESIS_SECRET);
        let public_key = key.verifying_key().to_bytes();
        let point = OutPoint {
            transaction_id: [57; 32],
            output_index: 0,
        };
        let (_, mut state) = pinned_genesis().unwrap();
        state.utxos.insert(
            point.clone(),
            Output {
                owner: address_from_public_key(&public_key),
                value: 1_000,
            },
        );
        let signed = |version| {
            let mut transaction = Transaction {
                version,
                inputs: vec![Input::key(point.clone(), public_key)],
                outputs: vec![Output {
                    owner: [58; 32],
                    value: 900,
                }],
            };
            *transaction.inputs[0].signature_mut() = key
                .sign(&transaction.signing_digest(0, &[1_000]).unwrap())
                .to_bytes()
                .to_vec();
            transaction
        };
        let (old, new) = (signed(PROTOCOL_VERSION), signed(TRANSACTION_VERSION));
        let at =
            |height| validate_pending_transactions_at(&state, std::slice::from_ref(&new), height);
        assert_eq!(
            at(activation - 1),
            Err(ConsensusError::Invalid("invalid transaction shape"))
        );
        assert_eq!(at(activation), Ok(100));
        // Version 3 stays valid after activation.
        assert_eq!(
            validate_pending_transactions_at(&state, std::slice::from_ref(&old), activation),
            Ok(100)
        );
        let mut unknown = old;
        unknown.version = TRANSACTION_VERSION + 1;
        assert_eq!(
            validate_pending_transactions_at(&state, &[unknown], activation),
            Err(ConsensusError::Invalid("invalid transaction shape"))
        );
    }

    #[test]
    fn wallets_switch_to_version_4_once_every_next_candidate_accepts_it() {
        let activation = chain_params().transaction_v4_height;
        let (_, mut state) = pinned_genesis().unwrap();
        // The next block can include lotteries from the tip and the two Heartbeats before it.
        state.height = activation + WINNER_WINDOW - 2;
        assert_eq!(next_block_transaction_version(&state), PROTOCOL_VERSION);
        state.height += 1;
        assert_eq!(next_block_transaction_version(&state), TRANSACTION_VERSION);
        let next = next_height(state.height).unwrap();
        let oldest = next - WINNER_WINDOW;
        assert_eq!(oldest, activation);
    }

    #[test]
    fn a_candidate_checks_htlc_timeouts_against_its_signed_lottery_height() {
        let candidate_key = SigningKey::from_bytes(&[27; 32]);
        let lottery_heartbeat = Heartbeat {
            height: 7,
            hash: [33; 32],
            parent_anchor: LEDGER_GENESIS_ANCHOR,
        };
        let mut tracked = ticket(MIN_TICKET_BUDGET, 2, 1);
        tracked.mining_public_key = candidate_key.verifying_key().to_bytes();
        let candidate = |timeout_height: u64| {
            let htlc = HtlcSpend::new(timeout_height);
            let refund = htlc.refund();
            let mut state = htlc.state(8);
            state.heartbeats = vec![lottery_heartbeat.clone()];
            state.minted = 1_000 + tracked.budget;
            let mut tracked = tracked.clone();
            let winner = (0u32..10_000)
                .find_map(|seed| {
                    tracked.lottery_seed[28..].copy_from_slice(&seed.to_be_bytes());
                    state.tickets = BTreeMap::from([(tracked.id, tracked.clone())]);
                    lottery_winners(&state, &lottery_heartbeat)
                        .unwrap()
                        .into_iter()
                        .next()
                })
                .expect("the ticket should win a pre-deadline lottery");
            let mut sidecar = Sidecar {
                header: CandidateHeader {
                    version: PROTOCOL_VERSION,
                    lottery_heartbeat: winner.heartbeat,
                    lottery_height: winner.heartbeat_height,
                    parent_anchor: winner.parent_anchor,
                    ticket_id: winner.ticket_id,
                    slot: winner.slot,
                    lottery_output: winner.output,
                    transactions_root: merkle_root(&[refund.id()]),
                    signature: Vec::new(),
                },
                transactions: vec![refund],
            };
            sidecar.header.signature = candidate_key
                .sign(&sidecar.header.signing_digest())
                .to_bytes()
                .to_vec();
            (state, sidecar)
        };

        // The tip is at 8, but the candidate's lottery height is 7.
        let (state, sidecar) = candidate(8);
        assert_eq!(
            validate_pending_transaction(&state, &sidecar.transactions[0]),
            Ok(100)
        );
        assert_eq!(
            validate_pending_candidate(&state, &sidecar),
            Err(ConsensusError::Invalid("HTLC refund before its timeout"))
        );
        let (state, sidecar) = candidate(7);
        assert_eq!(validate_pending_candidate(&state, &sidecar), Ok(100));
    }

    fn htlc_transaction(witness: Witness) -> Transaction {
        Transaction {
            version: TRANSACTION_VERSION,
            inputs: vec![Input {
                previous_output: OutPoint {
                    transaction_id: [1; 32],
                    output_index: 2,
                },
                condition: Condition::Htlc(HtlcCondition {
                    payment_hash: [3; 32],
                    recipient: KeyRef::ed25519([4; 32]),
                    refund: KeyRef::ed25519([5; 32]),
                    timeout_height: 6,
                }),
                witness,
            }],
            outputs: vec![Output {
                owner: [7; 32],
                value: 8,
            }],
        }
    }

    fn claim_witness(preimage: u8) -> Witness {
        Witness::HtlcClaim {
            preimage: [preimage; 32],
            signature: vec![9; 64],
        }
    }

    fn refund_witness() -> Witness {
        Witness::HtlcRefund {
            signature: vec![9; 64],
        }
    }

    fn key_transaction(version: u16, key: KeyRef) -> Transaction {
        Transaction {
            version,
            inputs: vec![Input {
                previous_output: OutPoint {
                    transaction_id: [1; 32],
                    output_index: 2,
                },
                condition: Condition::Key(key),
                witness: Witness::Key {
                    signature: vec![4; 64],
                },
            }],
            outputs: vec![Output {
                owner: [5; 32],
                value: 6,
            }],
        }
    }

    /// Like [`derived_ids_and_roots_match_their_known_answers`], for the version 4 encoding.
    #[test]
    fn version_4_encoding_matches_its_known_answers() {
        let claim = htlc_transaction(claim_witness(10));
        let refund = htlc_transaction(refund_witness());
        let key = key_transaction(TRANSACTION_VERSION, KeyRef::ed25519([3; 32]));
        let actual = [
            ("htlc address", claim.inputs[0].owner()),
            ("htlc claim id", claim.id()),
            (
                "htlc claim signing digest",
                claim.signing_digest(0, &[11]).unwrap(),
            ),
            ("htlc refund id", refund.id()),
            (
                "htlc refund signing digest",
                refund.signing_digest(0, &[11]).unwrap(),
            ),
            ("version 4 key id", key.id()),
            (
                "version 4 key signing digest",
                key.signing_digest(0, &[11]).unwrap(),
            ),
        ]
        .map(|(name, hash)| (name, hex_of(&hash)));
        let expected = [
            (
                "htlc address",
                "b16be2331ffadc66d4815388a19731055265a78b4b80e997acf39df8837752d5",
            ),
            (
                "htlc claim id",
                "14d3b67f8cdae29fe7414b416236aa919e4341f59fe98c925c3aab4cdaef9338",
            ),
            (
                "htlc claim signing digest",
                "4edecd6b0af886ce2a46c03ab15a3a3660991b6c7c9de8d8fdc12897c3860400",
            ),
            (
                "htlc refund id",
                "c310ff49eaed6feb8710830f8635523cfd0e3b98a9193724ae97bcece51f25fb",
            ),
            (
                "htlc refund signing digest",
                "3c1e6f91de059fde0e756288e9c839262e18930f67f3be66e1d4023920cf59e4",
            ),
            (
                "version 4 key id",
                "3d3a9d27f5695d1509949d55f8db73611658f8b316fff89f477aa53f74310688",
            ),
            (
                "version 4 key signing digest",
                "825fa8365cd6cc912562274be5728e16d03b519f38fc90c5f90228f075b389e9",
            ),
        ]
        .map(|(name, hex)| (name, hex.to_owned()));
        assert_eq!(actual, expected);
        // A plain Ed25519 key keeps its original address in every transaction version.
        assert_eq!(key.inputs[0].owner(), address_from_public_key(&[3; 32]));
    }

    #[test]
    fn a_version_4_signature_covers_the_spent_branch_but_not_the_preimage() {
        let digest = |transaction: &Transaction| transaction.signing_digest(0, &[11]).unwrap();
        let claim = htlc_transaction(claim_witness(10));
        let other_preimage = htlc_transaction(claim_witness(12));
        assert_eq!(digest(&claim), digest(&other_preimage));
        assert_ne!(claim.id(), other_preimage.id());
        assert_ne!(digest(&claim), digest(&htlc_transaction(refund_witness())));

        let mut later = htlc_transaction(refund_witness());
        let Condition::Htlc(htlc) = &mut later.inputs[0].condition else {
            unreachable!()
        };
        htlc.timeout_height += 1;
        assert_ne!(digest(&later), digest(&htlc_transaction(refund_witness())));
    }

    #[test]
    fn only_original_key_inputs_keep_the_original_encoding() {
        let legacy = key_transaction(PROTOCOL_VERSION, KeyRef::ed25519([3; 32]));
        assert!(legacy.legacy_layout());
        let version_4 = key_transaction(TRANSACTION_VERSION, KeyRef::ed25519([3; 32]));
        assert!(!version_4.legacy_layout());
        assert_ne!(legacy.id(), version_4.id());
        assert_ne!(
            legacy.signing_digest(0, &[1]).unwrap(),
            version_4.signing_digest(0, &[1]).unwrap()
        );

        // An older version cannot express these inputs, so it falls back to the new encoding,
        // which never matches an original transaction, and validation refuses it.
        let mut old_htlc = htlc_transaction(claim_witness(10));
        old_htlc.version = PROTOCOL_VERSION;
        let old_scheme = key_transaction(
            PROTOCOL_VERSION,
            KeyRef {
                scheme: 1,
                public_key: [3; 32],
            },
        );
        for transaction in [old_htlc, old_scheme] {
            assert!(!transaction.legacy_layout());
            assert_eq!(
                validate_transaction_shape(&transaction, u64::MAX),
                Err(ConsensusError::Invalid("invalid transaction shape"))
            );
        }
    }

    #[test]
    fn conditioned_inputs_round_trip_through_json() {
        let transaction = htlc_transaction(claim_witness(10));
        let json = serde_json::to_value(&transaction).unwrap();
        let input = &json["inputs"][0];
        assert!(input.get("public_key").is_none());
        assert_eq!(input["condition"]["htlc"]["timeout_height"], 6);
        assert_eq!(input["witness"]["htlc_claim"]["preimage"][0], 10);
        assert_eq!(
            serde_json::from_value::<Transaction>(json.clone()).unwrap(),
            transaction
        );

        let other_scheme = key_transaction(
            TRANSACTION_VERSION,
            KeyRef {
                scheme: 1,
                public_key: [3; 32],
            },
        );
        let other_json = serde_json::to_value(&other_scheme).unwrap();
        assert_eq!(other_json["inputs"][0]["condition"]["key"]["scheme"], 1);
        assert_eq!(
            serde_json::from_value::<Transaction>(other_json).unwrap(),
            other_scheme
        );

        let mut both_shapes = json.clone();
        both_shapes["inputs"][0]["public_key"] = serde_json::Value::from(vec![0u8; 32]);
        assert!(serde_json::from_value::<Transaction>(both_shapes).is_err());

        let mut short_preimage = json;
        short_preimage["inputs"][0]["witness"]["htlc_claim"]["preimage"] =
            serde_json::Value::from(vec![1u8; 31]);
        assert!(serde_json::from_value::<Transaction>(short_preimage).is_err());
    }

    /// Blocks are stored and relayed as JSON, so a stored block only decodes to the same bytes, and
    /// with them the same hash, while this shape stays as it is.
    #[test]
    fn transaction_json_keeps_its_stored_shape() {
        let transaction = Transaction {
            version: PROTOCOL_VERSION,
            inputs: vec![Input {
                previous_output: OutPoint {
                    transaction_id: [1; 32],
                    output_index: 2,
                },
                condition: Condition::Key(KeyRef::ed25519([3; 32])),
                witness: Witness::Key {
                    signature: vec![4; 4],
                },
            }],
            outputs: vec![Output {
                owner: [5; 32],
                value: 6,
            }],
        };
        let json = concat!(
            r#"{"version":3,"inputs":[{"previous_output":{"transaction_id":"#,
            r#"[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],"#,
            r#""output_index":2},"public_key":"#,
            r#"[3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3],"#,
            r#""signature":[4,4,4,4]}],"outputs":[{"owner":"#,
            r#"[5,5,5,5,5,5,5,5,5,5,5,5,5,5,5,5,5,5,5,5,5,5,5,5,5,5,5,5,5,5,5,5],"#,
            r#""value":6}]}"#,
        );
        assert_eq!(serde_json::to_string(&transaction).unwrap(), json);
        assert_eq!(
            serde_json::from_str::<Transaction>(json).unwrap(),
            transaction
        );
    }

    /// The browser wallet signs Ledger transactions itself; these vectors, one per transaction
    /// version, are generated by `wallet/wallet-core.js` and must stay byte-for-byte valid for the
    /// Rust validator.
    #[test]
    fn browser_wallet_vectors_match_rust_signing_and_verification() {
        for (version, vector) in [
            (
                PROTOCOL_VERSION,
                include_str!("../tests/vectors/browser_wallet_transaction.json"),
            ),
            (
                TRANSACTION_VERSION,
                include_str!("../tests/vectors/browser_wallet_transaction_v4.json"),
            ),
        ] {
            check_browser_wallet_vector(version, serde_json::from_str(vector).unwrap());
        }
    }

    fn check_browser_wallet_vector(version: u16, vector: serde_json::Value) {
        let transaction: Transaction =
            serde_json::from_value(vector["transaction"].clone()).unwrap();
        let signing_key = SigningKey::from_bytes(&[0; 32]);
        let public_key = signing_key.verifying_key().to_bytes();
        let hex = |bytes: &[u8]| {
            bytes
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        assert_eq!(vector["public_key_hex"], hex(&public_key));
        assert_eq!(
            vector["address_hex"],
            hex(&address_from_public_key(&public_key))
        );
        assert_eq!(transaction.version, version);
        assert_eq!(transaction.legacy_layout(), version == PROTOCOL_VERSION);
        let domain: &[u8] = if transaction.legacy_layout() {
            b"IUNA-TX-SIGN-v1"
        } else {
            b"IUNA-TX-SIGN-v2"
        };
        let values = serde_json::from_value::<Vec<Amount>>(vector["input_values"].clone()).unwrap();
        let genesis: Hash = (0..32)
            .map(|index| {
                let digits = &vector["genesis_hash"].as_str().unwrap()[index * 2..index * 2 + 2];
                u8::from_str_radix(digits, 16).unwrap()
            })
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        for (index, input) in transaction.inputs.iter().enumerate() {
            // Test builds use a fast genesis; the wallet signs for the pinned network.
            let digest = signing_digest(
                domain,
                SigningScope {
                    network_id: chain_params().id,
                    genesis_hash: &genesis,
                },
                &transaction.canonical(false),
                &values,
                index,
            )
            .unwrap();
            assert_eq!(vector["signing_digests"][index], hex(&digest));
            assert_eq!(input.legacy_key(), Some(&public_key));
            verify_signature(&public_key, &digest, input.signature()).unwrap();
        }
    }

    fn target_after_solvetime(parent_target: &BigUint, solvetime: u64) -> BigUint {
        let (_, mut state) = pinned_genesis().unwrap();
        state.height = 10;
        state.tip_target = biguint_hash(parent_target).unwrap();
        state.recent_timestamps = vec![
            chain_params().genesis_timestamp,
            chain_params().genesis_timestamp + solvetime,
        ];
        state.tip_timestamp = chain_params().genesis_timestamp + solvetime;
        BigUint::from_bytes_be(&expected_target(&state, 11).unwrap())
    }

    #[test]
    fn relative_asert_steers_each_target_towards_sixty_second_heartbeats() {
        let parent = BigUint::from_bytes_be(&MAX_TARGET) >> 20usize;

        assert_eq!(target_after_solvetime(&parent, 60), parent);
        assert!(target_after_solvetime(&parent, 1) < parent);
        assert!(target_after_solvetime(&parent, 600) > parent);
        // One half-life of excess solvetime doubles the target, one half-life short halves it.
        let half_life = ASERT_HALF_LIFE_SECS as u64;
        assert_eq!(
            target_after_solvetime(&parent, 60 + half_life),
            &parent * 2u8
        );
        let (_, mut state) = pinned_genesis().unwrap();
        state.height = 10;
        state.tip_target = biguint_hash(&parent).unwrap();
        state.recent_timestamps = vec![
            chain_params().genesis_timestamp + half_life,
            chain_params().genesis_timestamp + 60,
        ];
        assert_eq!(
            BigUint::from_bytes_be(&expected_target(&state, 11).unwrap()),
            &parent >> 1usize
        );
        // Long idle periods only relax the target to the maximum; they create no backlog.
        assert_eq!(
            target_after_solvetime(&parent, 30 * 24 * 60 * 60),
            BigUint::from_bytes_be(&MAX_TARGET)
        );
    }

    #[test]
    fn asert_targets_match_known_answers_and_track_the_exact_exponential() {
        // With a power-of-two parent the child is `factor << (184 + shifts)`, so each row pins
        // the 16-bit polynomial factor, the rounding of the exponent and the whole-number shift.
        let parent = BigUint::one() << 200usize;
        let half_life = ASERT_HALF_LIFE_SECS as f64;
        for (solvetime, factor, shifts) in [
            (-60_i64, 128_084_u32, -1_i64),
            (0, 129_571, -1),
            (1, 129_595, -1),
            (59, 131_047, -1),
            (60, 65_536, 0),
            (61, 65_549, 0),
            (1_800, 91_610, 0),
            (3_599, 129_546, 0),
            (3_660, 65_536, 1),
            (7_260, 65_536, 2),
        ] {
            let (_, mut state) = pinned_genesis().unwrap();
            state.height = 10;
            state.tip_target = biguint_hash(&parent).unwrap();
            let previous = chain_params().genesis_timestamp + 1_000;
            state.recent_timestamps =
                vec![previous, previous.checked_add_signed(solvetime).unwrap()];
            let target = BigUint::from_bytes_be(&expected_target(&state, 11).unwrap());
            let expected = BigUint::from(factor) << usize::try_from(184 + shifts).unwrap();
            assert_eq!(target, expected, "solvetime {solvetime}");

            let exact = 2f64.powf((solvetime - 60) as f64 / half_life);
            let approximated = f64::from(factor) / 65_536.0 * 2f64.powi(shifts as i32);
            assert!(
                (approximated / exact - 1.0).abs() < 1e-4,
                "solvetime {solvetime}: {approximated} vs {exact}"
            );
        }
    }

    #[test]
    fn block_one_keeps_the_genesis_target() {
        let (_, genesis) = pinned_genesis().unwrap();
        assert_eq!(expected_target(&genesis, 1).unwrap(), genesis.tip_target);
    }

    #[test]
    fn nonce_search_stops_when_requested() {
        let (_, mut genesis) = pinned_genesis().unwrap();
        // An unreachable target forces the search to run until it is stopped.
        genesis.tip_target = biguint_hash(&BigUint::one()).unwrap();
        let stop = AtomicBool::new(true);
        let mined = mine_child_until(
            &genesis,
            genesis.tip_timestamp + 60,
            [3; 32],
            Vec::new(),
            None,
            2,
            &stop,
        )
        .unwrap();
        assert!(mined.is_none());
    }

    #[test]
    fn counted_nonce_search_reports_actual_attempts() {
        let (_, genesis) = pinned_genesis().unwrap();
        let stop = AtomicBool::new(false);
        let hashes = AtomicU64::new(0);
        let mined = mine_child_until_counted(
            &genesis,
            genesis.tip_timestamp + 60,
            [3; 32],
            Vec::new(),
            None,
            2,
            &stop,
            &hashes,
        )
        .unwrap();
        assert!(mined.is_some());
        assert!(hashes.load(Ordering::Relaxed) > 0);
    }
}
