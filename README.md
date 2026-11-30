# iuna

iuna is an experimental cryptocurrency built around two connected protocols:
a Proof-of-Work **Heartbeat Chain** that produces a block about once a minute,
and a **Ledger Chain** that settles UTXO transactions about once every ten
heartbeats.

Ledger mining uses **Proof of Expenditure**. A mining ticket locks a chosen IUNA
budget for a limited number of heartbeats. That budget buys temporary lottery
weight and is streamed to Heartbeat miners; it is not burned and it is not
returned to the ticket owner. Equal expenditure buys equal temporary weight,
regardless of an owner's existing balance.

iuna runs as **mainnet** (`iuna-mainnet`). Mainnet is the former candidate
chain, carried forward unchanged, so its wire identifier is still
`iuna-mainnet-candidate`. The protocol is young and remains experimental.

## Protocol at a glance

- Heartbeats use SHA-256 Proof of Work and target 60 seconds.
- Ledger blocks target 10 heartbeats, or about 10 minutes.
- Mining tickets become active after confirmation and last 1–1,440
  heartbeats.
- Ticket expenditure is paid to Heartbeat miners over the ticket lifecycle.
- Ledger winners sign non-empty candidates; Heartbeat miners may only include them unchanged.
- A missed winner deadline settles as a deterministic empty, unsigned fallback.
- The Ledger winner receives the Ledger subsidy and its share of transaction
  fees.
- Legacy delay, burn, migration, recovery, and height-activation paths are not
  part of this protocol.

See [docs/protocol.md](docs/protocol.md) for the current protocol and
[docs/operator.md](docs/operator.md) for running the node and using its operator
API.

The browser wallet in `wallet/` is a separate self-custody client. It creates
or restores the same 24-word/Ed25519 wallet entirely in the browser, encrypts
the seed locally, reads public UTXOs from a node and submits only signed Ledger
transactions. The deployment serves it at `https://wallet.getiuna.org`.

The leaderboard in `stats/` is a static page that reads public statistics from
a node: Heartbeat miners, Ledger winners, ticket weight and the largest
balances. The deployment serves it at `https://stats.getiuna.org`; add
`?node=https://your-node.example` to read another node's public endpoint.

## Run a node

```sh
cargo run --release
```

By default the operator screen is available at `http://127.0.0.1:8080`; P2P
uses TCP port `9444` but accepts only local connections until **Settings →
Public node** is enabled. Public-node changes are stored in `~/.iuna/p2p.json`;
enabling/disabling the listener or changing its bind port takes effect after
restarting iuna, while a changed public announce address applies to new peer
connections immediately. Node data is stored in `~/.iuna`. On the first
upgrade from the old protocol, recognized legacy files are renamed
to collision-safe `.backup` files before the new data is created. A chain of
another network or genesis is set aside the same way; the wallet is kept. Initial
Setup creates wallets with a
24-word recovery phrase and backup check, restores an existing phrase, or
unlocks the encrypted local wallet. Management is available directly on the
loopback-only interface; the operator guide explains the security model for
other deployments.

`--network testnet` runs a node on the testnet instead: a separate chain whose
coins have no value, for trying things out. It keeps its own chain, wallet and
settings in `~/.iuna/testnet`, uses P2P port `19444` and starts from the peers
in `KNOWN_TESTNET_NODES.txt`. The desktop app switches between the two networks
from the network menu at the top right. A node of each network can run on the
same host; give one of them another `--http` address.

The public browser-wallet API is disabled by default. Public nodes can opt in
with a separate listener, for example `--wallet-endpoint 0.0.0.0:18662`; never
expose the operator listener as a substitute. The local Compose bootstrap and
the production DC node enable this listener explicitly.

## Contributing

iuna is an open experiment, and contributions of all kinds are welcome:

- Open a [pull request](https://github.com/iuna-labs/iuna/pulls) or
  [issue](https://github.com/iuna-labs/iuna/issues).
- Share feedback, questions, and failure reports on
  [Discord](https://discord.gg/wdk8cjkj2G).
- Run independent nodes and test synchronization, reorgs, tickets,
  wallet operations, and failure recovery.
- Review the protocol, test assumptions, report bugs, or suggest improvements.
