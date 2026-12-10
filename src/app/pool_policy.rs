//! How the node's mining pool pays the miners that connect to it. None of these choices are
//! consensus rules: consensus only checks the reward split a header names.

use serde::{Deserialize, Serialize};

use crate::consensus::{Address, Network, REWARD_SHARE_DENOMINATOR, RewardShare};

/// How a pool divides a block's Heartbeat payout. Every mode pays through the header's reward
/// split, so miners never depend on the node to pass their reward on.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PoolMode {
    /// Each miner works on its own blocks: a block it finds pays it the whole Heartbeat payout
    /// less the node's fee.
    #[default]
    Solo,
}

impl PoolMode {
    /// Miners whose work pays the same addresses share one block template. A solo miner gets
    /// its own; a mode that pays several miners per block would share one between them.
    pub fn template_key(self, miner: Address) -> Address {
        match self {
            Self::Solo => miner,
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
        }
    }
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
