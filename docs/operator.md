# IUNA operator API

The `iuna` binary serves public, read-only operator data and optional
wallet management routes from the address configured with `--http`. The default
is `127.0.0.1:8080`.

`GET /` serves the responsive Dashboard, Wallet, Mining, Pool, P2P, Chain,
Metrics and Settings screens. Initial Setup can create a new encrypted wallet, restore one
from its 24-word recovery phrase, or unlock an existing wallet file. An entered
operator token is kept in browser `sessionStorage`, never persistent local
storage.

## Startup

- `--network mainnet|testnet` picks the network; mainnet is the default. A
  testnet node keeps its data in a `testnet` directory below the default data
  directory, listens for P2P on port `19444` instead of `9444` and starts from
  `KNOWN_TESTNET_NODES.txt`. The HTTP listener stays at `127.0.0.1:8080`, so
  give one of two nodes on the same host another `--http` address.
- `IUNA_WALLET_PASSWORD` optionally unlocks an existing encrypted wallet. It
  deliberately does not create one: new wallets must go through Initial Setup
  so their recovery phrase is shown and checked.
- `IUNA_OPERATOR_TOKEN` enables mutating management routes. It must contain at
  least 32 bytes, should be generated with strong randomness, and is retained
  in application state only as a domain-separated SHA-256 hash.
- When management is enabled, `--http` must use a loopback address. A remote
  operator interface must be provided by a separately secured TLS proxy.
- A non-loopback `--http` listener only answers requests whose `Host` is an IP
  address, `localhost`, or a name given with `--http-host NAME` (repeatable),
  such as the host name of the ingress in front of it. A DNS-rebound page sends
  a host name of its own and is refused, so it cannot read the wallet's balance
  and activity. Anyone who can reach the port by address can still read them:
  bind `--http` to an interface that only the operator can reach.
- `--wallet-endpoint ADDRESS` explicitly enables the narrow public browser-wallet
  API on a separate listener. It is disabled when this option is absent and its
  port must differ from the operator and P2P listeners.

The public wallet listener keeps at most `256` connections open and the operator listener at most
`128`; connections over the cap are closed at once. A connection that sends or receives nothing
for `60` seconds is closed. At startup the node raises its open-file limit to the hard limit (at
most `10240`), so these caps leave room for P2P sessions and the chain database.

The wallet password and operator token are separate credentials. On the default
loopback listener, management is available without a token and rejects
cross-origin browser requests. `POST /api/wallet` creates, restores, or unlocks
the encrypted wallet in process memory. Use an operator token for the packaged
desktop app or any separately secured deployment.

The packaged desktop app creates a random 256-bit operator token at every
launch and keeps it in memory only, so a token never outlives the node it was
made for. Users choose the
wallet password themselves in Initial Setup. Node data defaults to `~/.iuna`.
On first startup after upgrading from the old protocol, recognized legacy
chain, wallet, UI and configuration files are preserved alongside it with a
collision-safe `.backup` suffix before the new stores are created. A chain of
another network or genesis, such as the earlier `iuna-devnet`, is set aside the
same way, while the wallet stays in use.
The operator token is passed to the local UI in a URL fragment, moved into
`sessionStorage`, and then immediately removed from the visible URL and browser
history entry. The UI sends it only with management `POST` requests; read-only
routes need no token, so polling never sends it.

## Read-only routes

- `GET /api/status` returns `network`, the wire identifier of the node's network
  (`iuna-mainnet-candidate` on mainnet, `iuna-testnet` on testnet), and
  `network_name`, the name to show (`iuna-mainnet` or `iuna-testnet`). It also
  returns Heartbeat, Ledger, mempool, wallet and management availability. Wallet totals distinguish the complete confirmed balance from
  the spendable balance after local mempool reservations.
  `management_requires_token` tells a browser whether it needs the operator
  token, and `pow_limit` is the easiest allowed target (difficulty 1), so
  clients can chart difficulty per block.
- `GET /api/heartbeats` returns rebuildable screen projection data. The optional
  `limit` (maximum `200`) and exclusive `before_height` query parameters page
  backwards through both Chain-screen rails.
- `GET /api/metrics` returns per-Heartbeat historical snapshots for the Metrics
  screen. `?limit=100` and `?limit=1000` select recent ranges; omitting `limit`
  returns all projected rows. Metrics include intervals, difficulty, Ledger
  transactions, compact chain bytes, supply, UTXOs and cumulative Ledger blocks.
  Mining-ticket counts and budgets follow their active lottery slots: a ticket
  appears after its six-block confirmation delay for exactly its duration, and
  its budget is split over those points with the protocol's exact integer weight
  distribution.
- `GET /api/mempool` returns pending Ledger transactions and Heartbeat mining
  tickets in separate arrays so the Chain screen can present both layers in a
  single overview.
- `GET /api/wallet/activity` returns the node wallet's pending transactions and
  tickets, and one 200-Heartbeat page of confirmed activity: what it sent,
  received or spent on tickets, plus Heartbeat and Ledger rewards won by this
  wallet. Pass `next_before_height` as the `before_height` query parameter to
  continue chronologically towards genesis.
- `GET /api/wallet/utxos` returns the node wallet's unspent outputs, largest
  first, which is also the order transfers spend them in. It pages with
  `offset` and `limit` (default `200`, maximum `1000`); `total` counts every
  output and `next_offset` is `null` on the last page.
- `GET /api/peer-targets` lists the outbound peers the node keeps dialling,
  with their source, connection state and latest error.
- `GET /api/mining-ticket-quote?duration=60` returns the consensus minimum
  expenditure budget both with and without a Ledger sidecar in the ticket's
  inclusion Heartbeat. Its recommended budget is the higher value and therefore
  remains valid across that inclusion-order uncertainty, including at halvings.
  It also returns the current active weight of other miners and the affordable,
  valid ticket budget that maximizes subsidy-only net EV against that weight;
  the budget is `null` when the unlocked wallet cannot fund the consensus minimum.

These routes do not expose signing or wallet mutation and remain available when
management is disabled.

## Public browser-wallet routes

These routes are opt-in and exist only on the separate listener configured with
`--wallet-endpoint`; they are never mounted on the operator listener.

The self-custody browser wallet uses four deliberately narrow routes:

- `GET /api/public/wallet/{64-character-address}` returns only that address's
  confirmed UTXOs, balance, spendable balance, historical `used` flag and
  current chain heights. The
  node keeps a per-owner index that it rebuilds once per new tip, so a lookup
  does not scan the whole UTXO set. Balances always cover every output; the
  UTXO list stops at `1,000` entries and then sets `utxos_truncated`.
- `POST /api/public/wallet-addresses` takes `{"addresses": [...]}` with 1 to
  `64` addresses and returns, in request order, each address's `used` flag,
  balance, spendable balance and UTXO count at one Heartbeat tip, plus the
  mempool transactions spending any of them. The browser wallet discovers its
  receive and change addresses with one such request per gap window and then
  loads UTXO pages only for addresses that still hold outputs.
- `POST /api/public/wallet-activity` takes the wallet's public key and complete
  discovered address set. It returns the same transfers, mining tickets,
  Heartbeat rewards and Ledger rewards as the operator wallet. Each transfer
  amount is the absolute wallet balance delta: outputs to those addresses minus
  the resolved inputs owned by those addresses. This includes change and fees
  correctly instead of treating all non-wallet outputs as the sent amount.
  Confirmed activity is paged by 200 whole Heartbeats; pass the returned
  `next_before_height` as `before_height` to continue without cutting off a
  busy Heartbeat or applying a separate limit per activity type.
- `POST /api/public/transactions` accepts a complete, client-side signed
  current-protocol `Transaction`. Consensus validation is performed before it
  enters the mempool and relay.

Every node mempool, for all submission paths, applies a relay policy on top of
consensus: a Ledger transaction must pay at least `1` unit per started `1,000`
canonical bytes. A typical transaction therefore needs a fee of `0.00000001
IUNA`. Free transactions are refused instead of filling the mempool, before
their signatures are checked. In a transaction with more than one output, each
output must hold at least `100,000` units (`0.001 IUNA`), because every node
keeps each unspent output in memory. A transaction with a single output may hold
less, so any balance can still be spent. Both wallets avoid smaller change by
spending another output. When there is none, the remainder has to go to the fee:
the browser wallet shows that before signing, the node wallet refuses the
transfer and names the fee it needs, and pool payouts add it.
A transaction larger than a Ledger block or a ticket larger than a Heartbeat
block is refused outright, since it could never be mined. A full mempool
(`10,000` transactions or `32 MiB` of transactions, or `4,096` tickets) only
admits an object that pays more per byte than the cheapest entries it then
replaces to make room. A ticket may also replace pending tickets
that spend the same inputs when it pays at least twice their combined fee and
more per byte; it never replaces a Ledger transaction. Heartbeat templates
take pending tickets by fee per byte, highest first. A Ledger block takes pending
transactions by fee per byte or by fee, whichever collects more in total. This is
policy, not consensus: a block containing a cheaper transaction is still
valid. Per-IP rate limiting belongs in the ingress in front of these routes.

These routes never receive a seed or password. Browser access is restricted to
`https://wallet.getiuna.org` and loopback origins for local testing. The deployment ingress exposes only `/api/public` on the
wallet host; management routes remain on the protected operator interface.

## Public statistics route

The same listener also serves `GET /api/public/stats?window=hour|day|week|all`
(default `day`) for the leaderboard at `https://stats.getiuna.org`:

- `mining` ranks Heartbeat miners and Ledger winners by blocks within the
  newest `60`, `1,440` or `10,080` Heartbeats, or the whole chain, with their
  rewards. It is read from the screen-data projection, so it can trail the tip
  briefly, and it leaves out genesis.
- `tickets` ranks mining keys by lottery weight in the current Heartbeat and
  shows the expenditure still locked in their tracked tickets.
- `balances` lists the largest confirmed balances per address. The node ranks
  them once per new tip, like the per-owner index.

Each ranking lists at most `25` entries. The route holds only chain data, so it
answers any origin with `Access-Control-Allow-Origin: *`; the wallet routes keep
their own allowlist. The deployment ingress routes `/api/public` on the stats
host to the same node.

## Management routes

Management requests use `Authorization: Bearer <IUNA_OPERATOR_TOKEN>` and JSON
bodies.

On an ordinary loopback-only node without an operator token, the same routes are
available to the node's own local interface. Requests must carry an `Origin`
that exactly matches the loopback `Host` they were sent to, so pages on other
localhost ports and DNS-rebound sites are rejected. This mode still trusts every
local user and process that can reach the port, because a non-browser client can
set both headers; use an operator token on shared machines.

`IUNA_INSECURE_OPERATOR_API=1` enables the same tokenless mode on a non-loopback
`--http` address. It is meant only for the Docker Compose development network:
any container on that bridge network can drive the nodes' wallets and mining.
Compose publishes the HTTP ports only on `127.0.0.1`. Like a loopback listener,
the node then answers only requests whose `Host` names a loopback address, so a
DNS-rebound page cannot read the wallet either. Never set it on a node holding
real funds.

`POST /api/wallet` accepts one of five actions:

```json
{
  "action": "create | restore | unlock | backup | change_password",
  "password": "at least 10 characters for create and restore",
  "recovery_phrase": "required only for restore",
  "new_password": "required only for change_password"
}
```

`create` returns the new 24-word recovery phrase once, with `Cache-Control:
no-store`. Initial Setup requires a three-word check before it lets the user
continue. `restore` accepts the complete phrase and creates an encrypted wallet
with the same Ed25519 key. `unlock` opens an existing wallet file. Creation and
restoration refuse to overwrite an existing wallet. `backup` verifies the
wallet password and returns the existing wallet's phrase, also with
`Cache-Control: no-store`. `change_password` re-encrypts the same seed under a
new password and atomically replaces the wallet file; the old password stops
working and the recovery phrase stays the same.

The recovery phrase is the durable backup. The password only encrypts the local
wallet file and can be different when a wallet is restored on another device.
Never share the phrase or keep it in a screenshot.

A new password needs at least 10 characters, in the node and in the browser
wallet alike. Unlocking accepts any existing password, so wallets created under
the earlier 8-character minimum still open.

The phrase uses the standard BIP39 English word list and checksum. Its 32 bytes
of entropy directly define the stable mining key and domain-separated hashes of
that entropy derive the rotating receive and change keys. It does not use the
BIP39 seed derivation or BIP32/SLIP-0010 paths that other wallets apply, so the
same 24 words restore this iuna wallet in the node and the browser wallet but
give different keys, or nothing useful, in other wallet software.

`POST /api/ledger-transactions` accepts:

```json
{
  "recipient": "32-byte-address-commitment-as-hex",
  "amount": 100000000,
  "fee": 1
}
```

`POST /api/mining-tickets` accepts:

```json
{
  "budget": 10000000,
  "duration": 60,
  "fee": 1
}
```

`POST /api/hash-mining` with `{ "enabled": true, "workers": 4 }` starts the
node's continuous Heartbeat miner with that many CPU threads; `false` stops it.
Worker counts are accepted from 1 through 256; using more workers than available
CPU cores is allowed but normally does not improve throughput.
The miner never waits for the 60-second interval: pacing comes only from proof
of work and the difficulty adjustment. It builds work from the current ticket
and signed-candidate pools, or the canonical empty deadline fallback, refreshes
that work every 10 seconds or when a peer
extends the tip, searches the SHA-256 nonce space, persists an active tip and
broadcasts a compact Heartbeat. Its state is reported as `heartbeat_mining_enabled` by
`GET /api/status`. `POST /api/hash-mining/heartbeat` remains available as a
low-level single-block operator endpoint.

`POST /api/ledger-mining` with `{ "enabled": true }` enables continuous Ledger
mining. The node immediately buys a ten-Heartbeat ticket. Its budget is this
miner's share of the equilibrium between all miners that hold ticket weight
during the ticket's active Heartbeats, pending tickets included: with `N` miners
that is `(N - 1) / N^2` of the expected subsidy. The consensus-recommended budget
is the lower bound and available wallet inputs are the upper bound. Counting
miners instead of reacting to their weight keeps nodes that decide at the same
time from overbidding together. The inclusion fee is `1` unit
while the next Heartbeat has room. Otherwise it is the lowest fee that outbids a
pending ticket per byte, up to the ticket's own budget; when even that is too
little, the ticket waits with a fee of `1` unit. If an automatic ticket is still
pending a Heartbeat later and has been outbid, the node replaces it with one that
pays more. While space is contested, a ticket spends only the outputs that pay
for the space they take. A pending ticket that someone else funded for this
node's mining key does not stop the node from buying its own. The node
recalculates the budget before buying another after each ten-Heartbeat interval. This preference and
the last purchase height survive restarts; it runs without an open browser. The
state is reported as `ledger_mining_enabled` by `GET /api/status`.

Whenever the wallet is unlocked, the node also watches its active tickets. If
one wins before its deadline and pending transactions exist, the wallet signs
the exact candidate body and the node relays it. This signing does not depend on
continuous ticket purchases being enabled. Heartbeat miners may include that
candidate unchanged; at the third inclusion slot they instead build the
mandatory empty unsigned fallback.

Continuous Ledger mining also performs bounded UTXO housekeeping. An automatic
ticket may consume up to `32` confirmed, unreserved wallet outputs and returns
their excess to the stable mining address as one change output. Reusing that
already-public identity prevents continuous mining from consuming the wallet's
rotating change-address recovery window. It preserves the largest output whenever
the remaining outputs can fund the ticket at no higher fee, keeping liquid funds available while
the ticket is pending. Manually submitted tickets retain minimal input selection
and rotating change addresses.

On an otherwise untouched chain, enabling the first miner also spends the
public RFC 8032 genesis test output into a protocol-valid bootstrap mining
ticket. Its inclusion fee gives the first Heartbeat miner its first spendable funds;
the ticket then starts the Proof of Expenditure lottery. This is one-time
bootstrap behavior: Heartbeat Proof of Work itself has no fixed subsidy.

The node keeps two small files of local, non-consensus state in its data
directory. `mempool.json` holds pending transactions, tickets and signed candidates; it is written
at most every 5 seconds when the mempool changed and again on shutdown. At the
next start every entry goes through normal validation again, so anything that
was mined or became invalid meanwhile is dropped. `mining.json` remembers whether
Heartbeat mining was on and with how many workers; mining resumes after a
restart once the wallet is unlocked.

`chain.sqlite3` holds the canonical blocks and a few full state checkpoints.
These thin out with age, roughly at 1/2, 3/4 and 7/8 of the chain, so their number
grows with the logarithm of the height. They only speed up deep reorgs, and the
node deletes and rebuilds them on every start. Blocks of a deep fork wait in
memory, up to 256 MiB, until that branch has more work than the active chain.

A node holds a lock on `node.lock` in its data directory while it runs. A second
node started on the same directory exits at once with an error instead of
writing the same files.

`POST /api/peers` with `{ "action": "add", "address": "203.0.113.7:9444" }`
starts dialling another outbound peer; `"remove"` stops dialling it and closes
the session. Addresses are `IP:port` or `host:port`; a host name resolves on every connection attempt. Peers added
this way are saved in `peers.json` in the data directory and restored at the
next start, next to any `--peer` arguments. `--bootstrap-peer` fills `peers.json`
only when that file does not exist yet, so a removed bootstrap peer stays
removed. Without it a node uses the peers in `KNOWN_NODES.txt` (`KNOWN_TESTNET_NODES.txt` on testnet), so a fresh
node finds the network on its own; `--no-bootstrap-peers` turns that off for a
private network. A node keeps at most `32` outbound
peers.

Hello messages also carry at most `8` outbound peers that answered with a valid Hello. A node
accepts only public `IP:port` entries from that list, skips its own advertised address and dials
them as temporary discovered targets: at most `8` in total, at most one per netgroup (IPv4 `/16`,
IPv6 `/32`), and at most `2` learned from any one session however often it resends Hello. Each Hello also carries a fresh random nonce per session: a
node that receives the nonce of one of its own open sessions has dialled itself, closes that
session and does not dial or learn that address again, even when it advertises `0.0.0.0`, until
the operator adds or removes it as a peer. A discovered `IP:port` that an outbound session already
reaches, for example through a configured host name, is not dialled a second time. A discovered target is dropped as soon as a dial or session
with it fails, which frees its slot for a peer another Hello names. The list is refreshed every
minute and discovered peers pass on their own reachable peers in turn, so the network can converge
beyond its initial bootstrap connections. Discovered targets do not consume the operator's
configured-peer allowance and are not written to `peers.json`.

A node accepts at most `128` inbound sessions, and at most `8` from one host (an IPv4 address or
an IPv6 `/64`). When every slot is taken, a newcomer evicts the youngest session of the netgroup
that holds the most sessions, so peers that connected first cannot keep the node closed to
everyone else. Protected from eviction are the oldest session of a few netgroups, sessions that
recently delivered a new block, transaction, ticket or candidate, and the longest-lived half of
the rest.

Accepted Heartbeats are re-advertised to other peers by inventory, while newly
accepted Ledger transactions and mining tickets are re-gossiped once. This lets
line and mesh topologies propagate data beyond a node's direct source peer
without creating endless echo loops.

The node generates the public lottery seed securely and uses the wallet public
key as the Ledger reward destination. Successful submissions return the object
ID and validated fee, reserve their inputs in the local mempool and relay the
object to connected peers.

Management routes return `401` for missing or invalid authentication, `423`
when the wallet is locked, `400` for invalid wallet actions, and `503` when
management is disabled.

## Mining pool

The node can open a Stratum v1 port so mining hardware such as a Bitaxe mines
Heartbeats through it. Stratum mining starts at the activation height in
`docs/protocol.md`; before it, miners can connect but get no work.

`POST /api/pool` with
`{ "enabled": true, "port": 3333, "mode": "solo", "fee_basis_points": 150 }`
opens the pool on all interfaces; `false` closes it. The mode is `solo` or
`fpps`. The default port is `3333`, or `13333` on testnet, and must differ from
the P2P port. The fee is in basis points (`150` is 1.5%, `0` keeps nothing,
`10000` everything). `payout_threshold` is in units, at least `1,000,000`
(`0.01 IUNA`), `1 IUNA` by default, and is kept when left out. Opening needs a
node wallet, because the fee is paid to its key; in `solo` mode the wallet may
stay locked. The settings are saved in `pool.json` and survive restarts. A new
port, switch or mode reopens the listener and drops connected miners, which
reconnect; a new fee applies from the next template. `GET /api/pool` returns the
settings, whether the pool listens (`listening`, `error`), why it has no work
(`work_error`), the activation height, the network difficulty, and every
connected miner with its IP address, hashrate estimate, difficulty and shares,
plus the last `50` blocks its miners found. For FPPS it also returns what the
pool owes in all (`owed`), the `100` most-owed accounts with what each is owed
and was paid, the last `50` payouts, and why the last payout round stopped
(`payout_error`). It is an operator route because it shows IP addresses.

Miners set the pool to `stratum+tcp://<node address>:<port>`, their user name to
the iuna address their blocks should pay, optionally followed by `.worker`, and
any password. In `solo` mode every miner works on its own blocks: a block it
finds pays its address `100% - fee` of the Heartbeat payout through the header's
reward split, and the node's key the rest. The node never holds a miner's
reward.

In `fpps` mode (full pay per share) all miners share one template whose whole
Heartbeat payout goes to the node's key. Each accepted share earns the
probability that a share of its difficulty is a block, its difficulty divided by
the network difficulty, times the template's Heartbeat payout (ticket slices and
fees included), less the fee. That payout counts for at most a tenth of the next
Ledger reward, `5 IUNA` before the first halving, so nobody can raise the price
of shares with a large ticket or fee. The node bears the variance: miners are
paid for their shares whether the pool finds blocks or not. Earned credit is
saved in `pool-ledger.json` every `10` seconds and when the node stops, so a
crash loses at most that much. The ledger holds at most `10,000` addresses;
beyond that FPPS refuses new ones. A share counts only while its job still
builds on the node's tip. Every minute the node pays every miner owed at least
the threshold, in whole units, with one Ledger transaction from the node wallet
with an output for each, at most `64`; the node pays the fee. The credit
drops and the ledger is saved as soon as the node accepts the transaction. A
payout stays pending until its transaction is `6` Heartbeats deep. If the
mempool loses it, the node sends the same transaction again; the amount is owed
again only once another spend of its inputs is `6` deep, so nobody is paid
twice.

`daily_loss_limit` in `POST /api/pool` is what payouts may exceed the earnings of
the pool's own blocks by in 24 hours, in units: `1,000 IUNA` by default, kept when
left out, and `null` for no limit. A pool that finds its blocks is never slowed
down by it, whatever its size; a fault or attack that earns shares without blocks
costs no more than this a day. Each block counts for the price its shares had. The
least owed are paid first; what the limit or the wallet leaves goes to the next as
a part of what it is owed, and the rest waits. `paid_last_day` and
`earned_last_day` in `GET /api/pool` give both sides.

The pool compares the blocks found with what the shares should have found
(`found_blocks` and `expected_blocks`), for each address and IP address it mines
from. When an honest miner would have such bad luck less than once in a million,
as with none in `14` expected blocks, that IP address is put on hold for that
address (`held_sources`): its shares are refused. An address is not paid while
every place it mined from is on hold (`held`), so a stranger who withholds blocks
under it cannot stop its owner. When all others together fall that short, every
payout is held (`payouts_held`), and `payout_error` says so. `POST
/api/pool/release` with `{ "address": "<address>" }` releases one address, and `{}`
lifts the hold on all payouts but leaves single addresses on hold; both start
counting anew. On a node without operator access, stop it and in
`pool-ledger.json` empty the `sources` of the address, or set the last `held` to
`false` and remove the `luck` after it.

Payouts need an
unlocked wallet with enough spendable funds; until then miners stay owed and
`payout_error` says why. Switching back to `solo` keeps paying what is owed. As
with any FPPS pool, a miner that withholds the blocks it finds still gets paid
for its shares, so offer FPPS only to miners you trust.

The pool rolls BIP320's version bits, gives each connection 4 bytes of
extranonce 1 with 4 bytes of extranonce 2, refreshes work on every new tip and
every 30 seconds, and aims each connection at one share per 10 seconds without
ever setting a share difficulty above the network's. A share must keep the job's
`ntime`. A miner that finds no share for a minute gets a lower difficulty. In
`fpps` mode, where the difficulty sets the price of a share, a new one starts
with the next template and a miner's `mining.suggest_difficulty` has no effect. The
pool serves at most `512` connections, `16` from one IP address, and templates
for `16` payout addresses. A connection that does not authorize within a minute, is silent for
15 minutes, or sends `100` rejected shares in a row is closed. So is one without
an accepted share for 10 minutes while more than half the connections are taken.
Connections refused for want of a slot are logged at most once a minute and
counted in `refused_connections` of `GET /api/pool`, next to `max_connections`.
Open the port to the local network only, unless remote miners should use it.

### Public status page

`stats_port` in `POST /api/pool` publishes the pool on a port of its own, on all interfaces, while
the pool is open. It is off by default, is kept when left out, and `null` switches it off. It must
differ from the pool and P2P ports. Changing it does not disconnect miners. `GET /api/pool` returns
it with `stats_listening` and `stats_error`. The port serves three read-only routes and nothing of
the operator or wallet API, so it needs no reverse proxy to shield it:

- `GET /` is a page for miners, for solo and FPPS pools alike: the pool's figures, how to connect,
  the blocks found, and one miner's figures by address.
- `GET /api/public/pool` returns the network, mode, fee, payout threshold, `stratum_port`, whether
  the pool is `open` and `has_work`, the activation height, network difficulty, hashrate, number of
  `miners` (addresses) and `connections`, and the last `50` blocks found since the node started.
- `GET /api/public/pool/miners/{64-character-address}` returns one address, all its connections
  together: hashrate, accepted, rejected and stale shares since each connected, best and last share,
  the blocks it found among those `50`, and for FPPS what it is owed (`unpaid`), was `paid`, and its
  payouts among the pool's last `50`. An address the pool does not know gets `404`.

Amounts are in units and times in Unix seconds. IP addresses, worker names, devices, a list of
miners and the node's own errors stay on the operator API. Anyone who knows an address can look up
its miner. Any website may read the routes, but a browser blocks a page served over `https` from
reading a plain `http` port: put a TLS proxy in front for that. The page tells miners to connect to
its own host name, so that name must reach the Stratum port too. Answers are at most `2` seconds old.
Each connection closes after its answer. The listener keeps at most `128` connections open, and `16` from one IP address; loopback and
private addresses, such as a reverse proxy's, are exempt from the second limit. Where NAT hides
clients behind a private address, as Docker's port publishing can, it therefore does not apply.
