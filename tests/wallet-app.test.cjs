const { test } = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');

const root = join(__dirname, '..');
const source = (path) => readFileSync(join(root, path), 'utf8');
const dataModule = (text) => `data:text/javascript;base64,${Buffer.from(text).toString('base64')}`;

let core;
let mnemonic;

test.before(async () => {
  const coreUrl = dataModule(source('wallet/wallet-core.js'));
  core = await import(coreUrl);
  const wordsUrl = dataModule(source('wallet/words.js'));
  const mnemonicSource = source('wallet/mnemonic.js')
    .replace('./words.js', wordsUrl)
    .replace('./wallet-core.js', coreUrl);
  mnemonic = await import(dataModule(mnemonicSource));
});

test('wallet uses canonical entropy and commits its Ed25519 public key', async () => {
  const phrase = `${Array(23).fill('abandon').join(' ')} art`;
  const entropy = await mnemonic.mnemonicEntropy(phrase);
  const wallet = await core.walletFromEntropy(entropy);

  assert.equal(entropy.length, 32);
  assert.equal(wallet.publicKeyHex, '3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29');
  assert.equal(wallet.addressHex.length, 64);
  assert.notEqual(wallet.addressHex, wallet.publicKeyHex);
  assert.equal(await mnemonic.validateMnemonic(phrase), phrase);
  await assert.rejects(mnemonic.validateMnemonic(`${Array(24).fill('abandon').join(' ')}`), /checksum/);
});

test('browser wallet builds signatures accepted by Ed25519', async () => {
  const wallet = await core.walletFromEntropy(new Uint8Array(32));
  const transaction = await core.buildSignedTransaction({
    wallet,
    utxos: [{ transaction_id: '11'.repeat(32), output_index: 3, value: 1_000_000, reserved: false }],
    recipient: '22'.repeat(32),
    amount: 600_000,
    fee: 10,
  });

  assert.equal(transaction.version, 3);
  assert.deepEqual(transaction.outputs.map((output) => output.value), [600_000, 399_990]);
  assert.notEqual(core.bytesHex(transaction.outputs[1].owner), wallet.addressHex);
  assert.equal(transaction.inputs[0].signature.length, 64);
  const publicKey = await crypto.subtle.importKey('raw', wallet.publicKey, 'Ed25519', false, ['verify']);
  assert.equal(
    await crypto.subtle.verify('Ed25519', publicKey, new Uint8Array(transaction.inputs[0].signature), await core.signingDigest(transaction, 0, [1_000_000])),
    true,
  );

  const next = await core.buildSignedTransaction({
    wallet,
    utxos: [{ transaction_id: '11'.repeat(32), output_index: 3, value: 1_000_000, reserved: false }],
    recipient: '22'.repeat(32),
    amount: 600_000,
    fee: 10,
    changeIndex: 1,
  });
  assert.notDeepEqual(next.outputs[1].owner, transaction.outputs[1].owner);
});

test('browser wallet loads every stable UTXO page before selecting inputs', async () => {
  const originalFetch = globalThis.fetch;
  const requests = [];
  globalThis.fetch = async (url) => {
    requests.push(String(url));
    const second = String(url).includes('utxo_offset=1000');
    return new Response(JSON.stringify({
      network: 'iuna-mainnet-candidate',
      heartbeat_height: 7,
      tip_hash: 'ff'.repeat(32),
      ledger_blocks: 1,
      balance: 3,
      spendable_balance: 3,
      utxos: [{ transaction_id: (second ? '22' : '11').repeat(32), output_index: 0, value: second ? 2 : 1, reserved: false }],
      utxos_truncated: !second,
      next_utxo_offset: second ? null : 1000,
    }), { status: 200, headers: { 'content-type': 'application/json' } });
  };
  try {
    const view = await core.fetchWalletView('https://wallet.getiuna.org', 'aa'.repeat(32));
    assert.equal(view.utxos.length, 2);
    assert.equal(view.utxos_truncated, false);
    assert.equal(view.next_utxo_offset, null);
    assert.equal(requests.length, 2);
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test('browser wallet discovers addresses in batches and loads outputs only where funded', async () => {
  const wallet = await core.walletFromEntropy(new Uint8Array(32));
  const receive0 = await wallet.keyAt(0, 0);
  const receive1 = await wallet.keyAt(0, 1);
  const change0 = await wallet.keyAt(1, 0);
  const change20 = await wallet.keyAt(1, 20);
  const used = new Set([receive0.addressHex, change0.addressHex, change20.addressHex]);
  const funded = new Set([change20.addressHex]);
  const chain = { network: 'iuna-mainnet-candidate', heartbeat_height: 7, tip_timestamp: 123, tip_hash: 'ff'.repeat(32), ledger_blocks: 1 };
  const json = (body) => new Response(JSON.stringify(body), { status: 200, headers: { 'content-type': 'application/json' } });
  const batches = [];
  const singles = [];
  const activityRequests = [];
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async (url, options = {}) => {
    if (String(url).endsWith('/api/public/wallet-activity')) {
      activityRequests.push(JSON.parse(options.body));
      return json({ ...chain, scanned_heartbeats: 7, pending: [], confirmed: [], next_before_height: null });
    }
    if (String(url).endsWith('/api/public/wallet-addresses')) {
      const { addresses } = JSON.parse(options.body);
      batches.push(addresses.length);
      return json({
        ...chain,
        addresses: addresses.map((address) => ({
          address,
          used: used.has(address),
          balance: funded.has(address) ? 5 : 0,
          spendable_balance: funded.has(address) ? 5 : 0,
          utxo_count: funded.has(address) ? 1 : 0,
        })),
        pending_transaction_ids: [],
      });
    }
    const address = String(url).split('/').pop().split('?')[0];
    singles.push(address);
    return json({
      ...chain,
      address,
      used: true,
      balance: 5,
      spendable_balance: 5,
      utxos: [{ transaction_id: '11'.repeat(32), output_index: 0, value: 5, reserved: false }],
      pending_transaction_ids: [],
      utxos_truncated: false,
      next_utxo_offset: null,
    });
  };
  try {
    const view = await core.fetchWalletView('https://wallet.getiuna.org', wallet);
    assert.equal(view.receive_index, 1);
    assert.equal(view.receive_address, receive1.addressHex);
    // Change index 20 sits at the edge of the first gap window, so discovery needs a second batch.
    assert.equal(view.change_index, 21);
    assert.equal(view.balance, 5);
    assert.deepEqual(singles, [change20.addressHex]);
    assert.equal(view.utxos[0].walletKey.addressHex, change20.addressHex);
    assert.deepEqual(view.activity, { ...chain, scanned_heartbeats: 7, pending: [], confirmed: [], next_before_height: null });
    assert.equal(activityRequests[0].public_key, wallet.publicKeyHex);
    assert.ok(activityRequests[0].addresses.includes(change20.addressHex));
    assert.deepEqual(batches, [41, 2, 20]);
    assert.ok(batches.every((size) => size <= 64));
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test('browser wallet stops address discovery at the scan limit when a node reports an unending used branch', async () => {
  const wallet = {
    publicKeyHex: '11'.repeat(32),
    addressHex: '22'.repeat(32),
    async keyAt(branch, index) {
      return { branch, index, addressHex: `${branch}${String(index).padStart(63, '0')}` };
    },
  };
  const originalFetch = globalThis.fetch;
  const scanned = [];
  globalThis.fetch = async (url, options = {}) => {
    if (String(url).endsWith('/api/public/wallet-activity')) {
      return new Response(JSON.stringify({ tip_hash: 'ff'.repeat(32), pending: [], confirmed: [] }), { status: 200, headers: { 'content-type': 'application/json' } });
    }
    assert.ok(String(url).endsWith('/api/public/wallet-addresses'));
    const { addresses } = JSON.parse(options.body);
    scanned.push(...addresses);
    return new Response(JSON.stringify({
      network: 'iuna-mainnet-candidate',
      heartbeat_height: 7,
      tip_timestamp: 123,
      tip_hash: 'ff'.repeat(32),
      ledger_blocks: 1,
      addresses: addresses.map((address) => ({
        address, used: true, balance: 0, spendable_balance: 0, utxo_count: 0,
      })),
      pending_transaction_ids: [],
    }), { status: 200, headers: { 'content-type': 'application/json' } });
  };
  try {
    const view = await core.fetchWalletView('https://wallet.getiuna.org', wallet);
    // The scan stops at index 1,000 of both branches, as the node wallet's does.
    assert.equal(scanned.length, 1 + 2 * 1000);
    assert.equal(view.balance, 0);
    assert.equal(view.change_index, 0);
    assert.ok(scanned.includes(view.receive_address), 'only a scanned address is shown');
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test('browser wallet loads a wallet that used change past the change limit', async () => {
  const wallet = {
    publicKeyHex: '11'.repeat(32),
    addressHex: '22'.repeat(32),
    async keyAt(branch, index) {
      return { branch, index, addressHex: `${branch}${String(index).padStart(63, '0')}` };
    },
  };
  const chain = { network: 'iuna-mainnet-candidate', heartbeat_height: 7, tip_timestamp: 123, tip_hash: 'ff'.repeat(32), ledger_blocks: 1 };
  const json = (body) => new Response(JSON.stringify(body), { status: 200, headers: { 'content-type': 'application/json' } });
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async (url, options = {}) => {
    if (String(url).endsWith('/api/public/wallet-activity')) {
      return json({ ...chain, scanned_heartbeats: 7, pending: [], confirmed: [], next_before_height: null });
    }
    const { addresses } = JSON.parse(options.body);
    // An older wallet handed out change up to index 990, past today's limit of 980.
    return json({
      ...chain,
      addresses: addresses.map((address) => ({
        address,
        used: address.startsWith('1') && Number.parseInt(address.slice(1), 10) <= 990,
        balance: 0,
        spendable_balance: 0,
        utxo_count: 0,
      })),
      pending_transaction_ids: [],
    });
  };
  try {
    const view = await core.fetchWalletView('https://wallet.getiuna.org', wallet);
    assert.equal(view.change_index, 0);
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test('browser wallet reuses an empty change address once every change index was used', async () => {
  const wallet = {
    publicKeyHex: '11'.repeat(32),
    addressHex: '22'.repeat(32),
    async keyAt(branch, index) {
      return { branch, index, addressHex: `${branch}${String(index).padStart(63, '0')}` };
    },
  };
  const change = (index) => `1${String(index).padStart(63, '0')}`;
  // Change 0 and 2 still hold an output.
  const funded = new Set([change(0), change(2)]);
  const chain = { network: 'iuna-mainnet-candidate', heartbeat_height: 7, tip_timestamp: 123, tip_hash: 'ff'.repeat(32), ledger_blocks: 1 };
  const json = (body) => new Response(JSON.stringify(body), { status: 200, headers: { 'content-type': 'application/json' } });
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async (url, options = {}) => {
    if (String(url).endsWith('/api/public/wallet-activity')) {
      return json({ ...chain, scanned_heartbeats: 7, pending: [], confirmed: [], next_before_height: null });
    }
    if (String(url).endsWith('/api/public/wallet-addresses')) {
      const { addresses } = JSON.parse(options.body);
      return json({
        ...chain,
        // Every change index below the limit was used.
        addresses: addresses.map((address) => ({
          address,
          used: address.startsWith('1') && Number.parseInt(address.slice(1), 10) < 980,
          balance: funded.has(address) ? 5 : 0,
          spendable_balance: funded.has(address) ? 5 : 0,
          utxo_count: funded.has(address) ? 1 : 0,
        })),
        pending_transaction_ids: [],
      });
    }
    const address = String(url).split('/').pop().split('?')[0];
    return json({
      ...chain,
      address,
      used: true,
      balance: 5,
      spendable_balance: 5,
      utxos: [{ transaction_id: '11'.repeat(32), output_index: 0, value: 5, reserved: false }],
      pending_transaction_ids: [],
      utxos_truncated: false,
      next_utxo_offset: null,
    });
  };
  try {
    const view = await core.fetchWalletView('https://wallet.getiuna.org', wallet);
    assert.equal(view.change_index, 1);
    // A second send skips change 2, which still holds an output.
    assert.equal(core.nextChangeIndex(view.change_index, view.empty_change_indexes), 3);
    assert.equal(core.nextChangeIndex(979, view.empty_change_indexes), 1);
  } finally {
    globalThis.fetch = originalFetch;
  }
  assert.equal(core.nextChangeIndex(5), 6);
  assert.equal(core.nextChangeIndex(978), 979);
  assert.equal(core.nextChangeIndex(979), 0);
  assert.equal(core.nextChangeIndex(undefined), 1);
});

test('sent activity separates pending, mined and dropped transactions', async () => {
  const wallet = await core.walletFromEntropy(new Uint8Array(32));
  const transaction = await core.buildSignedTransaction({
    wallet,
    utxos: [{ transaction_id: '11'.repeat(32), output_index: 3, value: 1_000_000, reserved: false }],
    recipient: '22'.repeat(32),
    amount: 600_000,
    fee: 1,
  });
  const inputs = core.spentOutpoints(transaction);
  assert.deepEqual(inputs, [`${'11'.repeat(32)}:3`]);

  const item = { id: 'tx', inputs };
  const unspent = [{ transaction_id: '11'.repeat(32), output_index: 3 }];
  const view = (fields) => ({ tip_hash: 'tip', utxos: [], pending_transaction_ids: [], ...fields });
  assert.equal(core.sentStatus(item, view({ utxos: unspent, pending_transaction_ids: ['tx'] })), 'pending');
  assert.equal(core.sentStatus(item, view({ utxos: unspent })), 'dropped');
  assert.equal(core.sentStatus(item, view()), 'sent');
  // Without a node there is no evidence either way.
  assert.equal(core.sentStatus(item, { utxos: [] }), 'pending');
});

test('browser wallet activity pages carry the wallet identity and cursor', async () => {
  const originalFetch = globalThis.fetch;
  let request;
  globalThis.fetch = async (url, options) => {
    request = { url: String(url), body: JSON.parse(options.body) };
    return new Response(JSON.stringify({ pending: [], confirmed: [], next_before_height: null }), {
      status: 200,
      headers: { 'content-type': 'application/json' },
    });
  };
  try {
    await core.fetchWalletActivity('https://wallet.getiuna.org', '11'.repeat(32), ['22'.repeat(32)], 600);
    assert.equal(request.url, 'https://wallet.getiuna.org/api/public/wallet-activity');
    assert.deepEqual(request.body, {
      public_key: '11'.repeat(32),
      addresses: ['22'.repeat(32)],
      before_height: 600,
    });
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test('browser wallet loads a reward breakdown from the public API', async () => {
  const originalFetch = globalThis.fetch;
  const requests = [];
  globalThis.fetch = async (url) => {
    requests.push(String(url));
    return new Response(JSON.stringify({ block_hash: 'aa'.repeat(32), heartbeat: { total: 1, owner: 'me', inputs: [] }, ledger: null }), {
      status: 200,
      headers: { 'content-type': 'application/json' },
    });
  };
  try {
    const breakdown = await core.fetchBlockRewards('https://wallet.getiuna.org', 'aa'.repeat(32));
    assert.equal(requests[0], `https://wallet.getiuna.org/api/public/rewards/${'aa'.repeat(32)}`);
    assert.equal(breakdown.heartbeat.total, 1);
    await assert.rejects(core.fetchBlockRewards('https://wallet.getiuna.org', '../wallet'), /Unknown block/);
    assert.equal(requests.length, 1);
  } finally {
    globalThis.fetch = originalFetch;
  }

  const app = source('wallet/app.js');
  assert.match(app, /data-action="reward" data-kind="\$\{rewardKind\}" data-hash="\$\{escape\(row\.id\)\}"/);
  assert.match(app, /action === "reward"\) await openRewardModal\(button\.dataset\)/);
  // Both apps describe reward inputs identically.
  const inputTable = (text, name) => text.match(new RegExp(`const ${name} = \\{([^;]+)\\};`))[1].replace(/\s+/g, ' ').trim();
  assert.equal(inputTable(app, 'REWARD_INPUTS'), inputTable(source('www/assets/iuna-ui.js'), 'IUNA_REWARD_INPUTS'));
  assert.equal(inputTable(app, 'REWARD_OUTPUTS'), inputTable(source('www/assets/iuna-ui.js'), 'IUNA_REWARD_OUTPUTS'));
  assert.match(app, /`\$\{output\.transaction_id\}:\$\{output\.output_index\}`/);
  for (const label of ['Ledger fee share', 'Inclusion fee', 'Ticket expenditure', 'Subsidy']) assert.ok(app.includes(label));
  assert.match(source('wallet/index.html'), /<div id="modal"><\/div>/);
});

test('wallet settings name reachable endpoints and previous wallets are explained', () => {
  const app = source('wallet/app.js');
  for (const key of ['iuna.wallets.v2', 'iuna.wallet.v1']) assert.ok(app.includes(`"${key}"`));
  assert.match(app, /previousNetworkNotice\(\)/);
  assert.doesNotMatch(app, /127\.0\.0\.1:8080/);
  for (const policy of source('nginx.conf').match(/connect-src [^;]+/g)) {
    assert.ok(policy.includes('http://127.0.0.1:18662'));
  }
  assert.match(app, /data-field="receive-address"/);
  assert.match(app, /copy-receive.*dataset\.value = view\.receive_address/s);
  assert.match(app, /Overview[\s\S]*Receive[\s\S]*Send[\s\S]*Activity/);
  assert.match(app, /bottom-nav/);
  assert.match(app, /heartbeatLabel\(\)/);
  for (const label of ['Transfers', 'Tickets', 'Heartbeat rewards', 'Ledger rewards']) {
    assert.ok(app.includes(label));
  }
  assert.match(app, /data-field="activity-more"/);
  assert.match(app, /new IntersectionObserver/);
  assert.doesNotMatch(app, /Load older activity/);
  // A view that loads after the wallet was locked or switched never replaces the current one.
  assert.match(app, /async function refresh[^]*?const owner = wallet;[^]*?fetchWalletView\(apiEndpoint\(\), owner\);\s*if \(wallet !== owner\) return false;\s*mergeLoadedActivity/);
  assert.match(app, /catch \(error\) \{\s*if \(wallet !== owner\) return false;/);
  assert.match(app, /submitTransaction\(apiEndpoint\(\), transaction\);[^]*?view\.change_index = nextChangeIndex\(view\.change_index, view\.empty_change_indexes\)/);
});

test('wallet only reserves fixed navigation space while it is visible', () => {
  const styles = source('wallet/styles.css');
  assert.match(styles, /#app\s*\{[^}]*min-height:\s*100dvh[^}]*padding:\s*42px 0 58px;[^}]*\}/);
  assert.match(styles, /#app:has\(> \.bottom-nav\)\s*\{\s*padding-bottom:\s*82px;\s*\}/);
  assert.doesNotMatch(styles, /#app\s*\{[^}]*padding-bottom:\s*82px/);
});

test('wallet app and deployment contain only the current protocol identity', () => {
  const combined = [
    source('wallet/index.html'),
    source('wallet/app.js'),
    source('wallet/wallet-core.js'),
  ].join('\n');
  assert.match(combined, /Heartbeat/);
  assert.match(combined, /Ledger/);
  assert.match(combined, /Ed25519/);
  assert.doesNotMatch(combined, /quantum|VDF|L1|L2/i);
  assert.match(source('config/deployment.yml'), /wallet\.getiuna\.org/);
  assert.doesNotMatch(source('config/deployment.yml'), /getiuna\.com/);
  assert.match(source('Dockerfile'), /COPY wallet \/site\/wallet/);
  assert.doesNotMatch(source('wallet/index.html'), /https?:\/\//);
  assert.match(source('scripts/inject_cloudflare_analytics.py'), /is_relative_to\(wallet_root\)/);
  assert.match(source('nginx.conf'), /Content-Security-Policy[^\n]+script-src 'self'/);
});

test('browser wallet signs for the pinned production genesis', () => {
  const [, documented] = source('docs/protocol.md').match(/genesis hash: `([0-9a-f]{64})`/);
  assert.ok(source('wallet/wallet-core.js').includes(`hexBytes("${documented}")`));
  assert.equal(JSON.parse(source('tests/vectors/browser_wallet_transaction.json')).genesis_hash, documented);
  const pinned = source('src/consensus.rs').match(/pub const MAINNET: ChainParams = ChainParams \{[^}]*?#\[cfg\(not\(any\(test, feature = "e2e"\)\)\)\]\n    genesis_hash: \[([^\]]+)\]/);
  const bytes = pinned[1].match(/0x[0-9a-f]{2}/g).map((byte) => byte.slice(2)).join('');
  assert.equal(bytes, documented);
});

test('browser wallet reproduces the vectors verified by the Rust validator', async () => {
  for (const [file, version] of [['browser_wallet_transaction.json', 3], ['browser_wallet_transaction_v4.json', 4]]) {
    const vector = JSON.parse(source(`tests/vectors/${file}`));
    const wallet = await core.walletFromEntropy(core.hexBytes(vector.seed_hex));
    const transaction = await core.buildSignedTransaction({
      wallet,
      utxos: [
        { transaction_id: '11'.repeat(32), output_index: 3, value: 1_000_000, reserved: false },
        { transaction_id: '33'.repeat(32), output_index: 0, value: 500_000, reserved: false },
      ],
      recipient: '22'.repeat(32),
      amount: 1_200_000,
      fee: 10,
      heartbeatHeight: vector.heartbeat_height,
    });

    assert.equal(transaction.version, version);
    assert.equal(wallet.publicKeyHex, vector.public_key_hex);
    assert.equal(wallet.privateKey.extractable, false);
    assert.deepEqual(transaction, vector.transaction);
    for (const [index, digest] of vector.signing_digests.entries()) {
      assert.equal(core.bytesHex(await core.signingDigest(transaction, index, vector.input_values)), digest);
    }

    const lied = await core.signingDigest(transaction, 0, [10, 500_000]);
    assert.notEqual(core.bytesHex(lied), vector.signing_digests[0]);
  }
});

test('browser wallet switches to version 4 when the node wallet does', () => {
  const consensus = source('src/consensus.rs');
  assert.match(consensus, /#\[cfg\(not\(any\(test, feature = "e2e"\)\)\)\]\n    transaction_v4_height: 46_600,/);
  assert.match(consensus, /pub const WINNER_WINDOW: u64 = 3;/);
  assert.equal(core.TRANSACTION_V4_HEIGHT, 46_600);
  // The next block may still include a lottery from two Heartbeats before the tip.
  assert.equal(core.transactionVersion(core.TRANSACTION_V4_HEIGHT + 1), 3);
  assert.equal(core.transactionVersion(core.TRANSACTION_V4_HEIGHT + 2), 4);
  assert.equal(core.transactionVersion(null), 3);
  assert.equal(core.transactionVersion('—'), 3);
});

test('incremental SHA-256 matches WebCrypto and resumes from a copied state', async () => {
  const webcrypto = async (bytes) => core.bytesHex(new Uint8Array(await crypto.subtle.digest('SHA-256', bytes)));
  const bytes = Uint8Array.from({ length: 70_000 }, (_, index) => (index * 31 + 7) & 0xff);
  for (const length of [0, 1, 55, 56, 63, 64, 65, 119, 120, 128, 1_000, 70_000]) {
    const slice = bytes.subarray(0, length);
    assert.equal(core.bytesHex(new core.Sha256().update(slice).digest()), await webcrypto(slice), `length ${length}`);
  }
  const prefix = new core.Sha256().update(bytes.subarray(0, 1_001));
  const tail = bytes.subarray(1_001, 1_005);
  assert.equal(core.bytesHex(prefix.clone().update(tail).digest()), await webcrypto(bytes.subarray(0, 1_005)));
  assert.equal(core.bytesHex(prefix.clone().update(tail).digest()), await webcrypto(bytes.subarray(0, 1_005)), 'the copied state is unchanged');
});

test('transfer sizes and limits match the node wallet', () => {
  const rust = source('src/app/consensus_node.rs');
  assert.match(rust, /const LEDGER_TEMPLATE_OVERHEAD_BYTES: usize = 512;/);
  assert.match(source('src/consensus.rs'), /pub const MAX_LEDGER_SIDECAR_BYTES: usize = 512 \* 1024;/);
  assert.equal(core.MAX_LEDGER_TRANSACTION_BYTES, 512 * 1024 - 512 - 8);
  assert.match(rust, /LEDGER_TEMPLATE_OVERHEAD_BYTES - 2 \* std::mem::size_of::<u32>\(\)/);
  assert.match(source('src/app/wallet_commands.rs'), /const LEDGER_INPUT_BYTES: usize = 143;/);
  assert.equal(core.transactionSize(2, 2), 376);
  assert.ok(core.transactionSize(core.MAX_TRANSFER_INPUTS, 2) <= core.MAX_LEDGER_TRANSACTION_BYTES);
  assert.ok(core.transactionSize(core.MAX_TRANSFER_INPUTS + 1, 2) > core.MAX_LEDGER_TRANSACTION_BYTES);
  assert.equal(core.minimumRelayFee(1_000), 1);
  assert.equal(core.minimumRelayFee(1_001), 2);
  assert.match(rust, /pub const MIN_RELAY_OUTPUT_VALUE: Amount = 100_000;/);
  assert.equal(core.MIN_RELAY_OUTPUT_VALUE, 100_000);
});

test('transfers spend the largest outputs and raise a too-low fee to the relay minimum', () => {
  const utxo = (index, value, reserved = false) => ({ transaction_id: index.toString(16).padStart(64, '0'), output_index: 0, value, reserved });
  const plan = core.planTransfer({ utxos: [utxo(1, 500_000), utxo(2, 10_000_000), utxo(3, 700_000), utxo(4, 6_000_000, true)], amount: 10_100_000, fee: 1 });
  assert.deepEqual(plan.selected.map((item) => item.value), [10_000_000, 700_000]);
  assert.equal(plan.raised, false);

  const dust = Array.from({ length: 20 }, (_, index) => utxo(index + 1, 1_000_000));
  const raised = core.planTransfer({ utxos: dust, amount: 15_000_000, fee: 1 });
  // 16 inputs plus change are 2,378 bytes, so the relay minimum is 3 units.
  assert.equal(raised.selected.length, 16);
  assert.equal(raised.fee, 3);
  assert.equal(raised.raised, true);

  const maximum = core.maximumTransfer(dust, 1);
  assert.deepEqual({ ...maximum }, { amount: 19_999_997, fee: 3, inputs: 20, limited: false });
  const exact = core.planTransfer({ utxos: dust, amount: maximum.amount, fee: maximum.fee });
  assert.equal(exact.selected.length, 20);
  assert.equal(exact.raised, false);
});

test('change too small to relay takes another output or joins the fee', async () => {
  const utxos = (...values) => values.map((value, index) => ({ transaction_id: (index + 1).toString(16).padStart(64, '0'), output_index: 0, value, reserved: false }));
  const plan = (values, amount) => {
    const { selected, fee, raised, leftover } = core.planTransfer({ utxos: utxos(...values), amount, fee: 1 });
    return { inputs: selected.length, fee, raised, leftover };
  };
  assert.deepEqual(plan([1_000_000, 500_000], 950_000), { inputs: 2, fee: 1, raised: false, leftover: 0 });
  assert.deepEqual(plan([1_000_000], 950_000), { inputs: 1, fee: 50_000, raised: true, leftover: 49_999 });
  assert.deepEqual(plan([200_001], 100_000), { inputs: 1, fee: 1, raised: false, leftover: 0 });
  assert.deepEqual(plan([10], 9), { inputs: 1, fee: 1, raised: false, leftover: 0 });
  assert.throws(() => plan([1_000_000], 99_999), /at least 0.001 IUNA/);
  // Raising the fee to the relay minimum of 3 units uses up the change.
  assert.deepEqual(plan(Array(20).fill(4_000), 79_997), { inputs: 20, fee: 3, raised: true, leftover: 0 });

  const wallet = await core.walletFromEntropy(new Uint8Array(32));
  const transfer = { wallet, utxos: utxos(1_000_000), recipient: '22'.repeat(32), amount: 950_000 };
  await assert.rejects(core.buildSignedTransaction({ ...transfer, fee: 1 }), /fee must be 0.0005 IUNA/);
  // The fee shown for confirmation is the one that gets signed.
  const transaction = await core.buildSignedTransaction({ ...transfer, fee: 50_000 });
  assert.deepEqual(transaction.outputs.map((output) => output.value), [950_000]);
});

test('a transfer needing more inputs than one transaction holds is refused', () => {
  const count = core.MAX_TRANSFER_INPUTS + 5;
  const utxos = Array.from({ length: count }, (_, index) => ({ transaction_id: index.toString(16).padStart(64, '0'), output_index: 0, value: 100_000_000, reserved: false }));
  assert.throws(
    () => core.planTransfer({ utxos, amount: (count - 1) * 100_000_000, fee: 1_000 }),
    new RegExp(`more than ${core.MAX_TRANSFER_INPUTS} outputs.*hold ${core.MAX_TRANSFER_INPUTS} IUNA`),
  );
  const maximum = core.maximumTransfer(utxos, 1);
  assert.equal(maximum.inputs, core.MAX_TRANSFER_INPUTS);
  assert.equal(maximum.limited, true);
  assert.equal(maximum.fee, core.minimumRelayFee(core.transactionSize(core.MAX_TRANSFER_INPUTS, 1)));
});

test('signing refuses a fee the node would not relay', async () => {
  const wallet = await core.walletFromEntropy(new Uint8Array(32));
  const utxos = Array.from({ length: 20 }, (_, index) => ({ transaction_id: (index + 1).toString(16).padStart(64, '0'), output_index: 0, value: 1_000_000, reserved: false }));
  await assert.rejects(
    core.buildSignedTransaction({ wallet, utxos, recipient: '22'.repeat(32), amount: 15_000_000, fee: 1 }),
    /below the relay minimum of 0.00000003 IUNA/,
  );
  const heartbeatHeight = core.TRANSACTION_V4_HEIGHT + 2;
  const transaction = await core.buildSignedTransaction({ wallet, utxos, recipient: '22'.repeat(32), amount: 15_000_000, fee: 3, heartbeatHeight });
  assert.equal(transaction.inputs.length, 16);
  assert.equal(core.canonicalTransaction(transaction).length, core.transactionSize(16, 2));
  // Version 3 inputs are 7 bytes smaller, so the estimate covers them too.
  const old = await core.buildSignedTransaction({ wallet, utxos, recipient: '22'.repeat(32), amount: 15_000_000, fee: 3 });
  assert.equal(core.canonicalTransaction(old).length + 16 * 7, core.transactionSize(16, 2));
});

test('browser wallet refuses a node of another network before showing its balances', async () => {
  const wallet = await core.walletFromEntropy(new Uint8Array(32));
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async (url, options = {}) => {
    const { addresses } = JSON.parse(options.body);
    return new Response(JSON.stringify({
      network: 'iuna-testnet',
      network_name: 'iuna-testnet',
      heartbeat_height: 7,
      tip_timestamp: 123,
      tip_hash: 'ff'.repeat(32),
      ledger_blocks: 1,
      addresses: addresses.map((address) => ({ address, used: false, balance: 0, spendable_balance: 0, utxo_count: 0 })),
      pending_transaction_ids: [],
    }), { status: 200, headers: { 'content-type': 'application/json' } });
  };
  try {
    await assert.rejects(
      core.fetchWalletView('https://wallet.getiuna.org', wallet),
      /works with iuna-mainnet; the node at https:\/\/wallet\.getiuna\.org runs iuna-testnet/,
    );
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test('amounts parse to exact units and format back unchanged', () => {
  const units = [
    ['0', 0],
    ['1', 100_000_000],
    ['0.00000001', 1],
    ['1.5', 150_000_000],
    [' 2.25 ', 225_000_000],
    ['007', 700_000_000],
    ['42076801', 4_207_680_100_000_000],
    ['90071992.54740991', Number.MAX_SAFE_INTEGER],
  ];
  for (const [text, expected] of units) {
    assert.equal(core.parseIuna(text), expected, text);
  }
  // Anything ambiguous is refused rather than read as another amount.
  for (const text of ['', '.5', '1.', '1,5', '1.000000001', '-1', '+1', '1e3', '0x10', '1 000', 'Infinity', '١', '1.5 IUNA']) {
    assert.throws(() => core.parseIuna(text), /at most 8 decimals/, JSON.stringify(text));
  }
  assert.throws(() => core.parseIuna('90071992.54740992'), /too large/);

  for (const [value, expected] of [
    [0, '0'],
    [null, '0'],
    [1, '0.00000001'],
    [150_000_000, '1.5'],
    [200_000_000, '2'],
    [100_000_010, '1.0000001'],
    ['4207680100000000', '42076801'],
    [-150_000_000, '-1.5'],
    [-1, '-0.00000001'],
  ]) {
    assert.equal(core.formatIuna(value), expected, String(value));
  }
  for (const value of [1, 9, 10, 99_999_999, 100_000_000, 123_456_789, 4_207_680_100_000_000, Number.MAX_SAFE_INTEGER]) {
    assert.equal(core.parseIuna(core.formatIuna(value)), value, String(value));
  }
});

test('an encrypted wallet opens only with its password and unaltered record', async () => {
  const phrase = `${Array(23).fill('abandon').join(' ')} art`;
  const wallet = await core.walletFromEntropy(await mnemonic.mnemonicEntropy(phrase));
  const password = 'correct horse battery';
  const record = await core.encryptWallet(phrase, password, wallet.publicKeyHex);

  assert.equal(record.publicKey, wallet.publicKeyHex);
  assert.doesNotMatch(JSON.stringify(record), /abandon/);
  const opened = await core.decryptWallet(record, password, mnemonic.mnemonicEntropy);
  assert.equal(opened.seedPhrase, phrase);
  assert.equal(opened.publicKeyHex, wallet.publicKeyHex);

  // A fresh salt and IV each time, so two backups of one seed share no ciphertext.
  const again = await core.encryptWallet(phrase, password, wallet.publicKeyHex);
  assert.notEqual(again.salt, record.salt);
  assert.notEqual(again.iv, record.iv);
  assert.notEqual(again.ciphertext, record.ciphertext);

  const other = await core.walletFromEntropy(new Uint8Array(32).fill(1));
  assert.notEqual(other.publicKeyHex, wallet.publicKeyHex);
  const flipped = (text) => `${text[0] === 'A' ? 'B' : 'A'}${text.slice(1)}`;
  for (const [name, attempt] of [
    ['wrong password', () => core.decryptWallet(record, 'correct horse battery!', mnemonic.mnemonicEntropy)],
    // The public key is authenticated data: relabelling the record breaks it.
    ['other public key', () => core.decryptWallet({ ...record, publicKey: other.publicKeyHex }, password, mnemonic.mnemonicEntropy)],
    ['altered ciphertext', () => core.decryptWallet({ ...record, ciphertext: flipped(record.ciphertext) }, password, mnemonic.mnemonicEntropy)],
    ['altered IV', () => core.decryptWallet({ ...record, iv: flipped(record.iv) }, password, mnemonic.mnemonicEntropy)],
    ['altered salt', () => core.decryptWallet({ ...record, salt: flipped(record.salt) }, password, mnemonic.mnemonicEntropy)],
  ]) {
    await assert.rejects(attempt, /Incorrect password or damaged wallet/, name);
  }

  // A record whose seed belongs to another key is refused even with the right password.
  const mislabelled = await core.encryptWallet(phrase, password, other.publicKeyHex);
  await assert.rejects(core.decryptWallet(mislabelled, password, mnemonic.mnemonicEntropy), /Incorrect password or damaged wallet/);

  await assert.rejects(core.encryptWallet(phrase, '123456789', wallet.publicKeyHex), /at least 10 characters/);
  assert.equal((await core.encryptWallet(phrase, '1234567890', wallet.publicKeyHex)).publicKey, wallet.publicKeyHex);
});
