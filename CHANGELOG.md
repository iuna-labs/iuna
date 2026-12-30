# Changelog

All notable changes to iuna are documented in this file. Releases are generated
from the Git history and Conventional Commit titles by `deployment.sh`.

## [Unreleased]

## [0.6.51] - 2026-12-30

### Added

- require 0.001 IUNA per output

## [0.6.50] - 2026-12-30

### Fixed

- relay and remember only validated objects
- fill Ledger blocks by fee per byte when that collects more

## [0.6.49] - 2026-12-29

### Fixed

- bound compact block reconstruction
- rank tickets by fee per byte and raise outbid automatic tickets

## [0.6.48] - 2026-12-26

### Added

- shorten long lists on the status page

### Documentation

- thank radbnl for the FPPS pool findings

## [0.6.47] - 2026-12-26

### Added

- limit daily FPPS payouts and hold those of withholding miners

### Fixed

- address review findings in payout limits and holds
- tie the payout limit to earnings and holds to their source

## [0.6.46] - 2026-12-25

### Fixed

- fix FPPS difficulty per template and resend lost payouts

## [0.6.45] - 2026-12-25

### Fixed

- cap the Heartbeat payout FPPS prices shares by

## [0.6.44] - 2026-12-25

### Fixed

- count each share once per parent block

## [0.6.43] - 2026-12-24

### Added

- publish a status page and read-only API for miners

## [0.6.42] - 2026-12-23

### Added

- serve 512 miners and free slots of miners without shares
- explain Stratum mining on the downloads page

### Tests

- connect the load test's miners in groups

### Maintenance

- unlock the mainnet node wallet at start
- put basic auth behind the admin IP allowlist
- refuse an empty admin password

## [0.6.41] - 2026-12-12

### Added

- offer FPPS next to solo

### Maintenance

- run the stratum.jhx.app pool in FPPS mode

## [0.6.40] - 2026-12-11

### Added

- offer an available update at launch

### Fixed

- keep at most 500 Heartbeats loaded on the Chain screen
- keep "i" popovers from being cut off by their panel

## [0.6.39] - 2026-12-11

### Added

- show the full node error and offer to report it on GitHub

### Maintenance

- open the mainnet Stratum pool on port 3333

## [0.6.38] - 2026-12-10

### Added

- mine Heartbeats as 80-byte Stratum headers after activation
- a Stratum v1 pool so mining hardware can mine Heartbeats
- a Pool screen to open the Stratum port and follow its miners

### Fixed

- report pending HTLC locks and make the status height optional
- address review findings in the Stratum pool and its payouts

### Documentation

- describe Stratum proof of work, reward splits and the mining pool

### Tests

- keep the outer repository's git variables out of the scratch repositories

### Maintenance

- activate Stratum proof of work at Heartbeat 49,700 on mainnet and 314 on testnet

## [0.6.37] - 2026-12-07

### Added

- spend conditions and the version 4 transaction encoding
- activate version 4 transactions with HTLC spends
- lock, claim and refund HTLCs for atomic swaps
- sign version 4 transactions in the browser wallet after activation

### Fixed

- update serde_json to 1.0.157 for RUSTSEC-2026-0649 and RUSTSEC-2026-0650

### Documentation

- describe spend conditions, HTLCs and version 4 activation

### Tests

- pin v3 signing digests and transaction JSON
- sync an HTLC claim to a peer and read it after a restart

## [0.6.36] - 2026-12-04

### Added

- light theme for the node UI; restyle wallet and stats

## [0.6.35] - 2026-12-03

### Added

- show mining odds, earnings and spending for both PoW and PoE

### Fixed

- center the Bitcoin odds curve on the people/companies split
- push the release tag even when the branch push fails
- count seconds instead of polls while waiting for the node
- say Heartbeat only once the two chains introduce it

### Build

- push the branch and tags after a successful deploy

## [0.6.34] - 2026-12-02

### Added

- drop the hedging copy and end the roadmap with trading
- redesign the homepage and downloads around fair mining
- restyle the link-preview card to match the new design
- explain fairness as a plain ticket lottery

### Fixed

- drop the platform pick and restore the small-screen animation
- render the release files at build time and revalidate pages
- format negative amounts and test amount parsing and wallet encryption

### Tests

- pin the halving boundary and the full subsidy schedule
- cover batch rejections, the ticket cap and ASERT known answers
- cover header checks, timestamp bounds, size limits and known-answer hashes
- cover ticket windows, winner inclusion and a reorg across a Ledger block
- refuse wrong and malformed operator tokens on every management route
- cover signed-candidate replacement and the full candidate pool
- refuse a chain store that does not replay to its own metadata
- refuse short recovery phrases and tampered wallet files

## [0.6.33] - 2026-11-30

### Added

- present the candidate chain as iuna mainnet
- choose the network at startup and add a testnet
- switch between mainnet and testnet from the network menu

### Fixed

- keep a network switch from hanging or leaving a node behind
- test the P2P port and site copy that actually ship
- recover from a network switch that cannot start its node

### Build

- run a testnet seed node next to the mainnet node
- accept RUSTSEC-2026-0620 while iuna builds on stable
- move to ed25519-dalek 3.0 and curve25519-dalek 5.1
- drop the one-off Ed25519 compatibility crate

## [0.6.32] - 2026-11-27

### Added

- frame the hero around fairness and preview how it works

### Fixed

- leave out tickets that spend the chosen candidate's inputs
- size the stored-block JSON limit for the densest valid blocks
- evict inbound sessions by netgroup and diversify discovered peers
- cap open connections and close idle ones on both listeners
- check compact block tickets before buffering them
- cache verified signatures so a new tip skips mempool re-checks

## [0.6.31] - 2026-11-26

### Fixed

- keep transfers working for wallets with many outputs
- hand back change indexes of objects that were never mined
- load browser wallets with change past index 980
- let wallet activity scrolling retry and load exactly once
- time unfinished lines from their first byte
- stop the node without blocking the event loop

## [0.6.30] - 2026-11-25

### Added

- animate how the chains and ticket lottery work

### Fixed

- cap pending Ledger transactions by bytes
- recognize a session with this node by a Hello nonce
- reuse an empty change address instead of running out
- refuse unknown host names on non-loopback listeners
- find wallet activity pages by height
- harden session and peer bookkeeping edge cases
- save the mempool last and let the desktop app stop the node
- accept the loopback management page on port 80
- do not fetch a deferred side branch again
- use a fresh Hello nonce per session
- address review notes on shutdown, change reuse and host refusal
- keep one outbound session per remote node

### Documentation

- correct the future-drift bound for fork blocks

### Maintenance

- run the live TCP tests before each commit

## [0.6.29] - 2026-11-24

### Fixed

- stop wallet activity from replaying blocks under the node lock
- stop untrusted Hellos from filling discovery for good
- refuse unminable and unpayable objects before signature checks
- report a failed wallet history read instead of an empty page
- drop pending compact blocks that arrived another way
- give a peer only a Hello-sized buffer until it sends one
- pause after a failed accept instead of spinning
- treat 6to4, NAT64 and Teredo peers like their real address
- make node state files survive a crash or power loss
- refuse to share a data directory with another running node
- rebuild a damaged UI database instead of refusing to start
- shut down gracefully on SIGTERM
- keep an archived database together with its WAL
- remember live blocks that fail full validation
- reject rebound hosts on tokenless non-loopback listeners
- do not mistake default public peers for this node

### Performance

- hash the shared signing digest prefix once per object
- encode each block once when filling a range batch
- keep wallet lookups off full chain and UTXO scans

## [0.6.28] - 2026-11-24

### Fixed

- restore bounded peer discovery

## [0.6.27] - 2026-11-23

### Fixed

- align public P2P checkbox label

## [0.6.26] - 2026-11-23

### Added

- restore public node settings
- align wallet and stats with node app

### Fixed

- update vulnerable desktop dependencies

## [0.6.25] - 2026-11-22

### Fixed

- keep fresh sync responsive

## [0.6.24] - 2026-11-21

### Fixed

- stop a silent node from holding the poll loop and startup screen

## [0.6.23] - 2026-11-21

### Fixed

- wait for the node's status before opening setup or login
- make the node startup screen modal and escapable

## [0.6.22] - 2026-11-21

### Fixed

- keep the chain and peers visible when one refresh response fails

## [0.6.21] - 2026-11-21

### Fixed

- bid the symmetric equilibrium share instead of a best response

## [0.6.20] - 2026-11-20

### Added

- make Lime the default accent and rename Safety orange to Orange

### Fixed

- keep a locked wallet's keys, funds and history private
- size the wallet's tabbed panel to its list
- style the recipient's contact picker like the buttons beside it

## [0.6.19] - 2026-11-20

### Fixed

- keep wallet list rows compact and let Send pick a contact

## [0.6.18] - 2026-11-20

### Added

- restyle the node app as an operator console
- add a Cmd/Ctrl+K palette to jump to screens, blocks and addresses

### Fixed

- show far blocks in place on the chain rails

## [0.6.17] - 2026-11-20

### Fixed

- keep the dashboard to node status and show the balance in the wallet

## [0.6.16] - 2026-11-19

### Fixed

- track cumulative ledger transactions

## [0.6.15] - 2026-11-19

### Added

- restructure the homepage around one clear message

### Fixed

- bump nginx to 1.30.7 for the nginx2root CVEs
- label cumulative ledger transactions

## [0.6.14] - 2026-11-17

### Fixed

- show syncing while the node fetches a side branch

## [0.6.13] - 2026-11-17

### Fixed

- pad the Ledger block fields in the block details

## [0.6.12] - 2026-11-17

### Fixed

- check relayed objects without copying the chain state
- keep the operator token off reads and renew it every launch
- let a full mempool admit objects that pay more per byte
- hold back forks from states behind the window
- open the Activity list from the dashboard's activity link

### Performance

- build block templates in one pass over the mempool
- answer block requests from an index of canonical hashes
- check relayed candidates' signatures before the lottery

### Build

- keep the update signing key away from build code

## [0.6.11] - 2026-11-17

### Added

- restructure the node app as a calm desktop wallet

## [0.6.10] - 2026-11-16

### Added

- link the stats page from the homepage menu
- give the stats page the app icon and a web manifest
- colour addresses and show each board's distribution

### Fixed

- keep metrics navigation responsive

## [0.6.9] - 2026-11-16

### Added

- add a public leaderboard at stats.getiuna.org

### Fixed

- send the stats page to the website image build

## [0.6.8] - 2026-11-14

### Added

- show derived addresses

### Fixed

- avoid unnecessary page scrolling
- preserve change addresses during mining

### Tests

- complete the project test gate

## [0.6.7] - 2026-11-13

### Added

- estimate ticket EV from active weight
- show sync progress card
- optimize automatic ticket budget

### Fixed

- improve mining info popovers

### Changed

- drop the single-wallet storage migration

### Documentation

- simulate the miner ticket discount

### Build

- remove older downloads after a successful deployment

### Maintenance

- remove the unused protocol visualization
- stop ignoring release-evidence

## [0.6.6] - 2026-11-12

### Added

- list reward outputs at the outpoints consensus credits

### Fixed

- drop a wallet view that loads after a lock or switch
- a reward of zero totals zero in, not unavailable

## [0.6.5] - 2026-11-11

### Fixed

- stop node wallet infinite scroll from freezing the app

## [0.6.4] - 2026-11-11

### Added

- load older activity with infinite scroll
- colour-coded activity codes like the node app
- reward breakdowns, Finalizer and contact links in block details

## [0.6.3] - 2026-11-11

### Fixed

- unify wallet and node history

## [0.6.2] - 2026-11-11

### Fixed

- correct activity and restore tab navigation

## [0.6.1] - 2026-11-10

### Fixed

- bootstrap the first Ledger ticket when mining resumes
- serve the browser wallet only from wallet.getiuna.org

## [0.6.0] - 2026-11-10

### Added

- commit outputs to unrevealed Ed25519 keys and rotate addresses
- discover addresses through a batched summary endpoint

### Fixed

- keep change addresses contiguous after rejected submissions

## [0.5.5] - 2026-11-09

### Added

- sign ledger candidates

## [0.5.4] - 2026-11-09

### Added

- show local mining power

### Fixed

- link the protocol document instead of the removed plan
- update sqlite after audit advisory

## [0.5.3] - 2026-11-08

### Fixed

- lead the homepage with what makes iuna fair
- remove the getting started guide
- keep the guide redirect on https
- remove the needless scrollbar from the dashboard
- open the transaction modal from wallet activity rows

## [0.5.2] - 2026-11-07

### Fixed

- bring back the release downloads
- let a fresh node find the network on its own
- show when the node is still catching up
- close the login as soon as the wallet unlocks
- keep a peer's height current when it announces known blocks

### Build

- stop the deploy cleanup trap from failing a finished release

## [0.5.1] - 2026-11-07

### Fixed

- move P2P back to TCP port 9444

## [0.5.0] - 2026-11-07

### Added

- make getting started guide interactive
- launch the Proof of Expenditure protocol as candidate mainnet

### Fixed

- pin genesis to the candidate launch time

## [0.4.70] - 2026-10-26

### Added

- add getting started guide

### Fixed

- remember dismissed interface tour

## [0.4.69] - 2026-10-24

### Added

- remove wallet mode
- add interactive interface tour

### Fixed

- update audited transitive dependencies
- update ctutils in auxiliary lockfiles
- satisfy Rust lint and test checks
- use released updater dependency
- account for burn ticket horizon
- install release targets for pinned toolchain

### Documentation

- thank community tester

### Tests

- align dashboard assertion with tour

### Maintenance

- update Rust toolchain and Tauri updater

## [0.4.68] - 2026-10-16

### Fixed

- reject private IPv4 embedded in IPv6

## [0.4.67] - 2026-10-16

### Fixed

- bound fork validation memory

## [0.4.66] - 2026-10-15

### Added

- add burn strategy outlook

### Fixed

- bound resident chain history safely and remove runtime panics
- refine burn outlook states
- update audited transport dependencies

### Tests

- update burn fee warning expectation

### Maintenance

- add lexandry code

## [0.4.65] - 2026-10-09

### Added

- add local contact book

### Fixed

- hide optimization prompt for pending inputs

### Changed

- group related controls into cards

## [0.4.64] - 2026-10-08

### Added

- bound memory use and index chain history

### Fixed

- collect peer burns before ticket finalization

## [0.4.63] - 2026-10-05

### Added

- add command number navigation shortcuts

### Fixed

- prune unreachable peers after initial retries

## [0.4.62] - 2026-10-05

### Added

- improve wallet and mining controls

## [0.4.61] - 2026-10-05

### Added

- add dice entropy setup

### Fixed

- clarify transaction amount direction

### Documentation

- simplify README

### Maintenance

- use GitHub as source repository

## [0.4.60] - 2026-10-04

### Added

- streamline node management screens

## [0.4.59] - 2026-10-03

### Fixed

- force revalidation of wallet assets so new versions load
- keep mempool conflicts from poisoning peers

## [0.4.58] - 2026-10-03

### Fixed

- return burn change to the spent hybrid address

## [0.4.57] - 2026-10-03

### Fixed

- include pending parents of attested v2 burns

## [0.4.56] - 2026-10-03

### Fixed

- select hybrid UTXOs for sends

### Performance

- optimize UTXO consolidation

## [0.4.55] - 2026-10-03

### Added

- warn when local VDF is too slow to finalize

## [0.4.54] - 2026-10-02

### Fixed

- aggregate v2 authorizations
- explain legacy recipients for hybrid funds

## [0.4.53] - 2026-09-30

### Fixed

- handle UI projection warm-up races

## [0.4.52] - 2026-09-30

### Added

- persist chain in incremental segments

### Fixed

- adjust last-block warning thresholds
- read chain tip from segmented chain metadata
- enable partition recovery workers after the split

### Performance

- serve management UI before warming UI data store

## [0.4.51] - 2026-09-30

### Added

- collapse mining event log by default

### Performance

- speed up startup on slower hardware

## [0.4.50] - 2026-09-29

### Fixed

- account for pending v2 inputs

## [0.4.49] - 2026-09-29

### Added

- show building block in chain overview

### Fixed

- handle burn leader ranks loading
- link hybrid burn committee identities

### Documentation

- update roadmap for 10k IUNA milestone

## [0.4.48] - 2026-09-29

### Added

- track value on revealed keys
- add consensus influence comparison charts

### Fixed

- preview consolidation without signing
- restore partition recovery coverage

## [0.4.47] - 2026-09-28

### Added

- aggregate v2 input authorizations
- gate mining and label owned addresses

### Fixed

- move v2 authorization aggregation to 4500
- recover balances across address gaps

## [0.4.46] - 2026-09-27

### Fixed

- include hybrid rewards in balance

## [0.4.45] - 2026-09-27

### Added

- track total UTXOs

### Fixed

- remove misleading wallet address chart
- recover hybrid addresses across pending gaps
- pin compatible tauri cli

## [0.4.44] - 2026-09-24

### Fixed

- optimize hybrid UTXOs

## [0.4.43] - 2026-09-24

### Added

- upgrade web wallet to hybrid addresses

## [0.4.42] - 2026-09-24

### Added

- rotate hybrid wallet addresses

## [0.4.41] - 2026-09-23

### Performance

- incrementally warm derived data

## [0.4.40] - 2026-09-23

### Fixed

- prioritize required hybrid anchor burn

## [0.4.39] - 2026-09-23

### Fixed

- finalize hybrid migration flows

## [0.4.38] - 2026-09-23

### Added

- enable hybrid rewards and burns

## [0.4.37] - 2026-09-22

### Fixed

- update Discord invite link

## [0.4.36] - 2026-09-22

### Added

- enable quantum migration flow
- expose compatible v2 mempool
- retain confirmed v2 history

### Fixed

- recover pending v2 transactions

## [0.4.35] - 2026-09-21

### Performance

- parallelize sync VDF verification

## [0.4.34] - 2026-09-15

### Added

- show transaction details
- show peer country codes

### Fixed

- render clone command as code

## [0.4.33] - 2026-09-15

### Added

- expose peer handshake details
- add dormant transaction v2
- verify dormant hybrid signatures
- prepare height 3000 quantum migration
- validate v2 transactions in mempool
- include v2 transactions in blocks
- update rustls

### Tests

- add quantum audit coverage
- run regular block-budget coverage post-activation

## [0.4.32] - 2026-09-13

### Fixed

- allow updater commands from local UI

## [0.4.31] - 2026-09-12

### Added

- prepare quantum-safe migration
- advertise quantum migration capabilities

### Documentation

- update protocol

## [0.4.30] - 2026-09-10

### Added

- add signed automatic updates

### Fixed

- include updater public key in Docker context
- use Rustls for cross-platform releases
- roll back failed release preparation
- use native roots for updater TLS
- cancel competing recovery finalizers

## [0.4.29] - 2026-09-10

### Added

- protect in-memory secrets

### Fixed

- reduce app icon mark size
- harden cheap denial of service paths
- pin candidate genesis
- evict lower-fee packages under pressure
- keep adversarial difficulty cache consistent
- honor local profile during initial sync
- tolerate stale fork gossip

### Changed

- type validation control flow

### Documentation

- update thanks
- remove stale release planning artifacts

## [0.4.28] - 2026-09-09

### Fixed

- show all transaction types by default

### Maintenance

- automate complete changelog generation

## [0.4.27] - 2026-09-09

### Added

- allow custom fee rates
- filter and paginate transactions

### Fixed

- explain oversized transactions
- restore macOS tray icon

## [0.4.26] - 2026-09-08

### Added

- support multiple and watch-only wallets

### Changed

- Refine landing page flow and spacing
- Add clean monochrome tray icon
- Show complete reward fee flow in wallet

## [0.4.25] - 2026-09-08

### Added

- highlight light wallet on downloads page

### Fixed

- use English throughout wallet

### Changed

- Show fees as reward source
- Optimize wallet consolidation preview
- Fix post-recovery ticket resumption test
- Stabilize sync resilience deployment test

## [0.4.24] - 2026-09-08

### Added

- add lightweight browser wallet
- expose wallet rewards and dedicated host

## [0.4.23] - 2026-09-07

### Added

- add public wallet endpoint

## [0.4.22] - 2026-09-07

### Changed

- Show wallet optimization only when relevant
- Show peer network issues as warnings
- Improve dashboard status details

## [0.4.21] - 2026-09-07

### Changed

- Add guided wallet UTXO optimization

## [0.4.20] - 2026-09-07

### Changed

- Restore automatic recovery liveness

## [0.4.19] - 2026-09-07

### Changed

- Start fallback VDFs before rank slots

## [0.4.18] - 2026-09-07

### Changed

- Test post-activation recovery convergence
- Fix P2P convergence after recovery partitions
- Add process-level P2P partition recovery gate
- Preserve P2P partition release evidence
- Audit live recovery chain evidence
- Add process-level sync resilience gate
- Update next release readiness milestone
- Refresh homepage positioning and roadmap

## [0.4.17] - 2026-09-05

### Changed

- Add compact Discord link to app sidebar
- Check for updates more often

## [0.4.16] - 2026-09-04

### Changed

- Refine development leaderboards UI

## [0.4.15] - 2026-09-04

### Changed

- Remove PLAN.md
- Show compact storage bytes in explorer
- Add chain storage and proof metrics
- Refine chain and leaderboard interactions

## [0.4.14] - 2026-09-04

### Changed

- Avoid finalizer anchor conflicts with pending transfers

## [0.4.13] - 2026-09-04

### Changed

- Fix ticket block size estimation
- Fix orphaned finalizer burn recovery
- Speed up and stabilize release soak
- Parallelize adversarial release tests

## [0.4.12] - 2026-09-03

### Changed

- Modernize website section navigation
- Add Cloudflare analytics to website build
- Add unified branding and site SEO
- Improve homepage scroll gesture handling
- Fix homepage scroll responsiveness
- Make wallet addresses open contact editor

## [0.4.11] - 2026-09-03

### Changed

- Trust locally verified chain across releases

## [0.4.10] - 2026-09-02

### Changed

- Add desktop tray background mode
- Fix Windows tray cross-build dependencies

### Documentation

- remove legacy protocol guidance

## [0.4.9] - 2026-09-02

### Fixed

- fit homepage title on mobile
- remove dashboard viewport overflow

### Changed

- Use mobile brand icon styling on desktop
- Restore brand icon hover animation
- Add non-moving menu click feedback

### Documentation

- simplify current protocol guide

## [0.4.8] - 2026-09-02

### Changed

- Make post-1000 release testing the default
- Refresh public site and live candidate docs
- Add website-only deployment mode
- Add management dashboard
- Refine homepage messaging
- Remove source build homepage link
- Skip repeated local chain VDF verification
- Update committee adversarial rejection tests
- Refine homepage visual design

## [0.4.7] - 2026-09-01

### Changed

- Queue burns for one block
- Extend post-activation burn E2E
- Run long deployment tests by default

## [0.4.6] - 2026-08-31

### Changed

- Improve transfer confirmation and address labels
- Bind burns to the current chain tip

## [0.4.5] - 2026-08-31

### Changed

- Add docker e2e checkpoints
- Fix transfer confirmation in production UI
- Add checkpoint e2e test scenarios

## [0.4.4] - 2026-08-30

### Changed

- Remove redundant management UI button
- Harden first-run password setup
- Bind transactions to chain identity
- Activate chain-bound signing at height 1000
- Add checksummed network addresses
- Add objective finality at height 1000
- Fix finalization stalls and committee grinding
- Fix vulnerable desktop dependencies
- Fix automatic burn fee rate handling
- Fix mine transaction replay inflation
- Fix cross-platform release builders

## [0.4.3] - 2026-08-29

### Changed

- Improve P2P chain synchronization
- Ignore .scratch

## [0.4.2] - 2026-08-28

### Changed

- Fix stale Windows installer selection
- Make management UI mobile friendly

## [0.4.1] - 2026-08-27

### Fixed

- resist block grinding from height 1000
- recover from forked block pages

### Changed

- Preserve client IPs for admin allowlist
- Rebuild incompatible UI caches on startup

### Performance

- fit large proofs to checkpoint budget

## [0.4.0] - 2026-08-26

### Changed

- Document fee distribution
- Validate reveal bundles before conflict handling
- Reset protocol around public burn bundles
- Add Stratum endpoint settings
- Harden burn bundle relay checks
- Add Stratum DoS limits
- Add fork snapshot adversarial tests
- Harden compact snapshot decoder
- Add supply invariant adversarial tests
- Harden HTTP auth abuse checks
- Add multi-node adversarial network test
- Add release-mode soak test
- Document operator failure playbooks
- Document mainnet candidate rehearsal
- Add operator health metrics
- Freeze mainnet candidate parameters
- Document candidate promotion path
- Add attack economics adversarial tests
- Add fuzzing plan and harnesses
- Run fuzz smoke checks during deployment
- Add mini-validator block precheck oracle
- Add mini-validator supply oracle
- Fix duplicate ticket creation with mini-validator
- Complete mini-validator consensus oracles
- Add economic sweep runner
- Model economic sweep dimensions
- Add performance budget adversarial tests
- Add partition chaos adversarial tests
- Harden persistence crash consistency
- Add candidate promotion rehearsal
- Document candidate upgrade rollback flow
- Document security review checklist
- Add wallet config fuzz target
- Add P2P and Stratum performance budget tests
- Cover local chain reset persistence
- Cover combined economic sweep pressure
- Cover recovery block oracle rules
- Align release fuzz gates
- Validate release fuzz run override
- Cover release fuzz gate wiring
- Remove release gate text tests
- Cover future block P2P policy
- Cover atomic P2P block batch rejection
- Add local Docker testnet startup passwords
- Configure local testnet mining roles
- Remove obsolete fee penalty style
- Improve Docker setup and block loss accounting
- Enforce rank-specific burn committee rewards
- Optimize Rust VDF prover
- Add chiavdf compatibility test
- Move long adversarial tests out of pre-commit
- Review wallet security for candidate
- Stabilize chain persistence test
- Rebroadcast local burn bundles
- Request missing burn bundles over gossip
- Keep candidate protocol version at one
- Simplify burn bundle gossip docs
- Fix genesis finalization display
- Limit setup peer discovery dials
- Fix testnet burn defaults and bundle quorum UI
- Fix local burn committee quorum handling
- Restore conservative genesis burn defaults
- Improve local testnet burn defaults and warnings
- Expand ticket-backed burn committees
- Cancel stale VDF work
- Project UI data outside requests
- Page P2P chain synchronization
- Block management UI while syncing
- Deduplicate automatic finalization skip logs
- Make metrics projection incremental
- Report incremental block sync progress
- Add burn bundle selection details
- Add network reset migration flow
- Prepare candidate network messaging and admin access
- Show block reward fee flow
- fix local testnet profile for compose nodes
- Add website service to Docker Compose
- Simplify VDF benchmark documentation
- Test and harden protocol invariants
- Keep admin IP allowlist outside version control
- Invalidate stale sync work on chain reset
- Use app version for UI cache busting
- Optimize compact block storage
- Use compact storage size for block consensus
- Archive legacy chain databases on startup
- Support genesis deployments with fresh PVCs
- Recreate permanent PVC for genesis deployments
- Harden genesis deployment rollout
- Fix adversarial fixture ticket IDs
- Speed up release checks and update fuzz lock

## [0.3.10] - 2026-08-18

### Changed

- Harden reveal committee lineage selection
- Style markdown files in git browser

## [0.3.9] - 2026-08-17

### Changed

- Harden p2p block import and mempool sizing
- Activate reveal bundle signature thresholds
- Fix automatic burn fees after activation
- Lower long-test budgets

## [0.3.8] - 2026-08-16

### Changed

- Test zero-fee blinded creation rejection
- Fix recovery finalization liveness
- Harden peer discovery address handling
- Constrain block detail transaction list height

## [0.3.7] - 2026-08-15

### Changed

- Add testnet chaos property coverage
- Add project roadmap
- Add max send amount button
- Block zero-fee spam after activation
- Add devnet node runner callout

## [0.3.6] - 2026-08-14

### Changed

- Add adversarial reveal and p2p regression tests
- Gate reveal fee mask attribution at height 750

## [0.3.5] - 2026-08-14

### Changed

- Add development mode metrics UI

## [0.3.4] - 2026-08-14

### Changed

- Reject transactions too large for blocks
- Activate unique-owner reveal committees at height 500
- Fix deployment bug
- Refine downloads page layout

## [0.3.3] - 2026-08-13

### Changed

- Remove redundant build step
- Show reveal metrics and finalizer status
- Improve mobile homepage hero

## [0.3.2] - 2026-08-13

### Changed

- Make windows build cache persistent
- Use getiuna.org domain
- Support re-deploying
- Add redirect to new domain
- Polish static source browser
- Enable external links from desktop UI
- Fix version update badge comparison
- Specify thanks
- Move address book form into recipient picker
- Improve deployment script

## [0.3.1] - 2026-08-12

### Changed

- Fix release artifact container path
- Build Windows desktop artifact in Docker
- Use socket address for deployed node announce
- Add new admin UI endpoint
- Fix static git clone over HTTP
- Highlight Discord links on homepage
- Invalidate missed fallback tickets

## [0.3.0] - 2026-08-12

### Changed

- Add README community badges
- Fix VDF modulus and reset consensus gates
- Use crate PBKDF2 for auth passwords
- Remove CI test
- Add static deployment site
- Fix deployment version replacement
- Preserve deployment replacement captures

## [0.2.47] - 2026-08-11

### Changed

- Add thanks page
- Improve reveal bundle timing and UTXO selection
- Fix UTXO range selection clicks
- Improve UI data cache consistency

## [0.2.46] - 2026-08-11

### Changed

- Fix initial block rail rendering
- Show chain reset result as global flash

## [0.2.45] - 2026-08-11

### Changed

- Improve block loading skeleton
- Use warm UI cache for chain endpoints
- Persist UI chain indexes
- Request snapshot for single block fork errors
- Add local chain reset action

## [0.2.44] - 2026-08-11

### Changed

- Improve UI polling performance

## [0.2.43] - 2026-08-11

### Changed

- Split large modules
- Improve initial chain and metrics loading

## [0.2.42] - 2026-08-10

### Changed

- Improve gossip peer exchange discovery

## [0.2.41] - 2026-08-10

### Changed

- Add UI-configurable P2P bind port
- Improve UI chain data performance

## [0.2.40] - 2026-08-10

### Changed

- Aggregate finalizer fees at activation height

## [0.2.39] - 2026-08-10

### Changed

- Prune stale inbound peers
- Harden UI polling after idle
- Show wallet transaction timestamps
- Add wallet address book
- Defer heavy UI refreshes by tab
- Improve mining event log feedback

## [0.2.38] - 2026-08-09

### Changed

- Allow two mine actions per anchor

## [0.2.37] - 2026-08-09

### Changed

- Limit mine actions per anchor

## [0.2.36] - 2026-08-08

### Changed

- Add configurable PoW mining workers

## [0.2.35] - 2026-08-08

### Changed

- Improve local mining status and PoW resilience
- Stop automatic PoW worker when disabled

## [0.2.34] - 2026-08-08

### Changed

- Separate finalizer anchor burns

## [0.2.33] - 2026-08-08

### Changed

- Use default burn settings for genesis mode

## [0.2.32] - 2026-08-07

### Changed

- Address testnet feedback UI and recovery settings
- Add sparse network chaos stability test
- Improve mempool ordering and block byte breakdown

## [0.2.31] - 2026-08-07

### Changed

- Highlight new mempool items
- Make automatic burns preserve configured amount
- Increase fallback finalizer slot delay
- Count blinded inputs in circulation until reveal

## [0.2.30] - 2026-08-07

### Changed

- Fix metrics accounting and desktop sleep

## [0.2.29] - 2026-08-06

### Changed

- No notable changes recorded.

## [0.2.28] - 2026-08-06

### Changed

- No notable changes recorded.

## [0.2.27] - 2026-08-06

### Changed

- No notable changes recorded.

## [0.2.26] - 2026-08-06

### Changed

- No notable changes recorded.

## [0.2.25] - 2026-08-05

### Changed

- No notable changes recorded.

## [0.2.24] - 2026-08-05

### Changed

- No notable changes recorded.

## [0.2.23] - 2026-08-05

### Changed

- No notable changes recorded.

## [0.2.22] - 2026-08-05

### Changed

- Refine blinded mempool protocol

## [0.2.21] - 2026-08-05

### Changed

- Split blinded fees with reveal list makers

## [0.2.20] - 2026-08-05

### Changed

- Add reveal bundle committee
- Compact reveal bundle storage

## [0.2.19] - 2026-08-04

### Changed

- Persist owned blinded transactions

## [0.2.18] - 2026-08-04

### Changed

- No notable changes recorded.

## [0.2.17] - 2026-08-04

### Changed

- No notable changes recorded.

## [0.2.16] - 2026-08-04

### Changed

- No notable changes recorded.

## [0.2.15] - 2026-08-04

### Changed

- No notable changes recorded.

## [0.2.14] - 2026-08-04

### Changed

- No notable changes recorded.

## [0.2.13] - 2026-08-03

### Changed

- Queue automatic burns as blinded mempool items

## [0.2.12] - 2026-08-03

### Changed

- Require plaintext burn in blinded blocks

## [0.2.11] - 2026-08-03

### Changed

- Remove burn claims
- Add blinded transaction commit reveal

## [0.2.10] - 2026-08-03

### Changed

- Add iuna pronunciation to homepage
- Split claimed burn fees with attesters
- Add burn claim metrics screen

## [0.2.9] - 2026-08-03

### Changed

- Document protocol overview
- Fix burn leader ranks modal data mapping
- Enforce finalizer rank time slots

## [0.2.8] - 2026-08-02

### Changed

- Avoid visible loaders during polling
- Refresh chain data after setup completion
- Add initial setup node mode choice

## [0.2.7] - 2026-08-02

### Changed

- Add required burn for mine actions
- Clarify PoW mining controls
- Add recovery finalization path
- Add burn inclusion claims
- Remove required burn mine reward setting
- Show burn leader ranks in block detail
- Fix desktop app icon
- Normalize fallback VDF retarget samples

## [0.2.6] - 2026-07-31

### Changed

- Paginate management datasets
- Run automatic PoW mining independently

## [0.2.5] - 2026-07-31

### Changed

- Simplify README and landing page copy
- Clarify landing page join options
- Verify announced P2P address ownership
- Make inbound P2P explicitly public
- Close transient P2P verification sessions
- Show verified inbound peer addresses

## [0.2.4] - 2026-07-31

### Changed

- Update website join options
- Add configurable P2P announce address
- Dampen VDF retarget oscillation
- Use BIP-39 wallet seed phrases
- Add metrics block range filter
- Prefill setup bootstrap peer

## [0.2.3] - 2026-07-30

### Changed

- Fix metrics chart bootstrap points
- Allow VDF rounds above legacy limit
- Split transaction gossip batches

## [0.2.2] - 2026-07-30

### Changed

- Add optional blockchain metrics tracking

## [0.2.1] - 2026-07-30

### Changed

- Add settings screen
- Reject zero enabled burn rate

## [0.2.0] - 2026-07-29

### Changed

- Add desktop release artifacts
- Fix Windows desktop artifact upload
- Fix macOS desktop app signing

## [0.1.14] - 2026-07-29

### Changed

- Clean up runtime logging
- Constrain transaction scroll areas
- Show disabled pending UTXOs
- Filter wallet transactions from backend
- Limit inbound P2P connections

## [0.1.13] - 2026-07-29

### Changed

- Harden mempool sync and auth
- Harden block timing with network-adjusted time
- Harden management UI requests
- Simplify management UI modes
- Fix network time replay edge cases
- Refine brand icon
- Resize management UI brand mark
- Highlight basic peer errors

## [0.1.12] - 2026-07-28

### Changed

- Expose transaction gossip rejections
- Validate protocol addresses for canonical fees
- Fix PoW mine rewards and bounded search
- Sync mempools through peer status

## [0.1.11] - 2026-07-28

### Changed

- Move web assets under www
- Clarify iuna homepage positioning
- Reject conflicting mempool gossip acknowledgements

## [0.1.10] - 2026-07-28

### Changed

- Clean up stale mine actions

## [0.1.9] - 2026-07-28

### Changed

- Run background sync in setup mode

## [0.1.8] - 2026-07-28

### Changed

- Fix stale outbound peer cleanup

## [0.1.7] - 2026-07-28

### Changed

- Fix p2p setup sync and private peer discovery

## [0.1.6] - 2026-07-28

### Changed

- Ignore private peer discovery addresses

## [0.1.5] - 2026-07-28

### Changed

- Remove public default port examples
- Fix setup peer genesis adoption

## [0.1.4] - 2026-07-27

### Changed

- Improve peer management UI
- Add network health overview
- Track peer activity freshness
- Add peer bans and version notice
- Add bootstrap peer setup

## [0.1.3] - 2026-07-27

### Changed

- Fix release publishing without checkout

## [0.1.2] - 2026-07-27

### Changed

- Use current macOS Intel release runner
- Clarify homepage join options

## [0.1.1] - 2026-07-27

### Changed

- Add Linux ARM release artifact

## [0.1.0] - 2026-07-26

### Changed

- Initial commit
- Harden consensus and refresh node UI
- Move runtime configuration into UI
- Require burn transaction before VDF mining
- Move initial setup into UI config flow
- Add recovery phrase wallet setup
- Change default HTTP UI port
- Make genesis VDF calibration adaptive
- Improve setup seed verification feedback
- Reward genesis starter and show block miners
- Keep burn rate edits stable during polling
- Persist burn rate configuration
- Add fees and block size limits
- Move mining settings into mining screen
- Refine transaction card styling
- Validate wallet send form
- Rename project to Luun
- Add rolling burn ticket window
- Clarify wallet setup recovery phrase
- Require fresh wallet for genesis
- Add mining economics break-even
- Add P2P diagnostics and fix partial reads
- Load wallet transaction history from backend
- Migrate ledger transactions to UTXO model
- Guard against repeated wins from one burn ticket
- Add transaction UTXO detail modal
- Add UTXO coin selection regression tests
- Improve transaction visibility and p2p delivery
- Use microluun amount units
- Add manual UTXO selection for transfers
- Fix advanced UTXO transfer form
- Add UTXO selection shortcuts
- Add PoW mine actions for issuance
- Use mine action for genesis issuance
- Move genesis creation into chain UI
- Revert "Move genesis creation into chain UI"
- Revert "Use mine action for genesis issuance"
- Refine mining controls and PoW issuance
- Add miner-chosen mine fees
- Add management UI authentication
- Add wallet security and fee-rate mining UI
- Add Stratum mining support
- Add fallback block finalizers
- Move public site to GitHub Pages
- Add property tests for chain invariants
- Clarify Luun website USP
- Rename project to iuna
- Polish iuna docs and Pages setup
- Add release builds and fix Pages setup
- Update GitHub Actions to Node 24 versions
- Set block target to ten minutes
