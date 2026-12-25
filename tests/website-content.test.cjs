const { test } = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const vm = require('node:vm');

const publicFiles = [
  'README.md',
  'www/index.html',
  'www/downloads.html',
];

function content(path) {
  return readFileSync(join(__dirname, '..', path), 'utf8');
}

test('the homepage says Heartbeat only once the two chains introduce it', () => {
  const html = content('www/index.html');
  const beforeChains = html.slice(html.indexOf('<body'), html.indexOf('<section id="how"'));
  assert.doesNotMatch(beforeChains, /Heartbeat/);
  assert.match(beforeChains, /<h3>A draw every minute\.<\/h3>/);
});

test('public protocol copy uses Heartbeat, Ledger, and expenditure vocabulary', () => {
  const combined = publicFiles.map(content).join('\n');

  for (const expected of [
    'Heartbeat Chain',
    'Ledger Chain',
    'Proof of Expenditure',
    'Mainnet · live',
    '9444',
  ]) {
    assert.match(combined, new RegExp(expected));
  }

  for (const obsolete of [
    /experimental L1/i,
    /proof[- ]of[- ]burn/i,
    /verifiable delay/i,
    /devnet-v2/i,
    /protocol-v2/i,
  ]) {
    assert.doesNotMatch(combined, obsolete);
  }
});

test('canonical documentation has no parallel v2 identity', () => {
  const combined = [content('docs/operator.md'), content('docs/protocol.md')].join('\n');

  assert.doesNotMatch(combined, /devnet-v2/i);
  assert.doesNotMatch(combined, /protocol-v2/i);
  assert.doesNotMatch(combined, /operator-v2/i);
});

test('container and deployment defaults match the canonical toolchain and ports', () => {
  const deployment = [
    content('Dockerfile.local-testnet'),
    content('Dockerfile.node'),
    content('KNOWN_NODES.txt'),
    content('deployment.sh'),
    content('config/deployment.yml'),
    content('src-tauri/tauri.conf.json'),
  ].join('\n');

  assert.match(deployment, /rust:1\.99\.1-bookworm/);
  assert.match(content('Dockerfile.node'), /EXPOSE 8080 18662 9444/);
  const compose = content('docker-compose.yml');
  assert.match(compose, /127\.0\.0\.1:8081:8080/);
  assert.match(compose, /127\.0\.0\.1:18662:18662/);
  assert.match(compose, /--wallet-endpoint/);
  assert.match(compose, /127\.0\.0\.1:8082:8080/);
  assert.match(compose, /IUNA_INSECURE_OPERATOR_API: "1"/);
  assert.doesNotMatch(deployment, /rust:1\.88(?:\.0)?-bookworm|18661/i);
});

test('a deployment pushes its release tag even when the branch push fails', () => {
  const { execFileSync, spawnSync } = require('node:child_process');
  const { copyFileSync, mkdtempSync, rmSync, writeFileSync } = require('node:fs');
  const { tmpdir } = require('node:os');

  const root = mkdtempSync(join(tmpdir(), 'iuna-push-'));
  // A git hook runs this suite with GIT_INDEX_FILE, GIT_DIR and the like set for the outer
  // repository; inherited, they would point the scratch repositories at its index.
  const env = {
    ...Object.fromEntries(Object.entries(process.env).filter(([name]) => !name.startsWith('GIT_'))),
    GIT_AUTHOR_NAME: 'test', GIT_AUTHOR_EMAIL: 'test@example.invalid',
    GIT_COMMITTER_NAME: 'test', GIT_COMMITTER_EMAIL: 'test@example.invalid',
    GIT_CONFIG_GLOBAL: '/dev/null', GIT_CONFIG_NOSYSTEM: '1',
  };
  const git = (cwd, ...args) => execFileSync('git', args, { cwd, env, stdio: 'pipe' }).toString().trim();
  const push = (cwd, tag) => spawnSync('bash', ['-c', `source ./deployment.sh && push_to_remote ${tag}`], { cwd, env, encoding: 'utf8' });
  try {
    const remote = join(root, 'remote.git');
    const local = join(root, 'local');
    const other = join(root, 'other');
    git(root, 'init', '--bare', '-b', 'main', remote);
    git(root, 'init', '-b', 'main', local);
    copyFileSync(join(__dirname, '..', 'deployment.sh'), join(local, 'deployment.sh'));
    git(local, 'add', 'deployment.sh');
    git(local, 'commit', '-m', 'first');
    // No upstream is configured: the branch is pushed by name.
    git(local, 'remote', 'add', 'origin', remote);
    git(local, 'tag', '-a', 'v1.0.0', '-m', 'Release v1.0.0');
    git(local, 'tag', 'scratch');

    let result = push(local, 'v1.0.0');
    assert.equal(result.status, 0, result.stderr);
    assert.equal(git(remote, 'rev-parse', 'main'), git(local, 'rev-parse', 'HEAD'));
    assert.equal(git(remote, 'tag', '--list'), 'v1.0.0');

    // Someone else lands a commit, so the next branch push is rejected; the tag still goes out.
    git(root, 'clone', remote, other);
    writeFileSync(join(other, 'other.txt'), 'other');
    git(other, 'add', 'other.txt');
    git(other, 'commit', '-m', 'other');
    git(other, 'push', 'origin', 'main');
    writeFileSync(join(local, 'release.txt'), 'release');
    git(local, 'add', 'release.txt');
    git(local, 'commit', '-m', 'release');
    git(local, 'tag', '-a', 'v1.0.1', '-m', 'Release v1.0.1');

    result = push(local, 'v1.0.1');
    assert.equal(result.status, 1);
    assert.match(result.stderr, /deployed, but these pushes failed/);
    assert.match(result.stderr, /git push origin HEAD:refs\/heads\/main/);
    assert.doesNotMatch(result.stderr, /refs\/tags\/v1\.0\.1/);
    assert.equal(git(remote, 'tag', '--list').split('\n').sort().join(','), 'v1.0.0,v1.0.1');
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('a successful deployment removes older releases from downloads', () => {
  const { execFileSync } = require('node:child_process');
  const { copyFileSync, mkdtempSync, mkdirSync, readdirSync, rmSync, writeFileSync } = require('node:fs');
  const { tmpdir } = require('node:os');

  const script = content('deployment.sh');
  const main = script.slice(script.indexOf('\nmain() {'));
  // Both release paths prune only after their deployment returned.
  assert.equal(main.match(/deploy_docker_image "\$version" "\$genesis"\n\s*prune_old_downloads "\$version"/g)?.length, 2);

  // The script resolves downloads/ next to itself, so a copy keeps the real directory untouched.
  const root = mkdtempSync(join(tmpdir(), 'iuna-prune-'));
  try {
    copyFileSync(join(__dirname, '..', 'deployment.sh'), join(root, 'deployment.sh'));
    mkdirSync(join(root, 'downloads', 'desktop'), { recursive: true });
    const files = [
      '.gitkeep',
      'latest.json',
      'iuna-v0.5.10-linux-x86_64.tar.gz',
      'iuna-v0.6.5-linux-x86_64.tar.gz',
      'iuna-v0.6.5-linux-x86_64.tar.gz.sig',
      // Newer than the deployed release, as after redeploying an older tag.
      'iuna-v0.6.60-linux-x86_64.tar.gz',
      'iuna-v0.6.6-linux-x86_64.tar.gz',
      'iuna-v0.6.6-windows-x86_64-desktop-setup.exe.sig',
    ];
    for (const file of files) writeFileSync(join(root, 'downloads', file), file);
    writeFileSync(join(root, 'downloads', 'desktop', 'latest.json'), '{}');

    execFileSync('bash', ['-c', 'source ./deployment.sh && prune_old_downloads 0.6.6'], { cwd: root, stdio: 'pipe' });

    assert.deepEqual(readdirSync(join(root, 'downloads')).sort(), [
      '.gitkeep',
      'SHA256SUMS',
      'desktop',
      'iuna-v0.6.6-linux-x86_64.tar.gz',
      'iuna-v0.6.6-windows-x86_64-desktop-setup.exe.sig',
      'iuna-v0.6.60-linux-x86_64.tar.gz',
      'latest.json',
    ]);
    assert.deepEqual(readdirSync(join(root, 'downloads', 'desktop')), ['latest.json']);
    const sums = readFileSync(join(root, 'downloads', 'SHA256SUMS'), 'utf8');
    assert.match(sums, /iuna-v0\.6\.6-linux-x86_64\.tar\.gz/);
    assert.doesNotMatch(sums, /iuna-v0\.6\.5|iuna-v0\.5\.10/);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('downloads page lists the release artifacts and the source build', () => {
  const downloads = content('www/downloads.html');

  assert.match(downloads, /cargo run --release/);
  assert.match(downloads, /<h2>Mine with your own hardware<\/h2>/);
  // The public pool's terms are the ones its deployment sets.
  const pool = JSON.parse(content('config/deployment.yml').match(/pool\.json: \|\n\s*(\{.*\})/)[1]);
  assert.match(downloads, /stratum\+tcp:\/\/stratum\.jhx\.app\nPort +3333\n/);
  assert.deepEqual([pool.enabled, pool.port, pool.mode], [true, 3333, 'fpps']);
  assert.ok(downloads.includes(`less a ${pool.fee_basis_points / 100}% fee`));
  assert.ok(downloads.includes(`automatic from ${pool.payout_threshold / 100_000_000} IUNA`));
  // Its status page is public at the same host name, through the ingress only.
  const deployment = content('config/deployment.yml');
  assert.equal(pool.stats_port, 3334);
  assert.match(downloads, /href="https:\/\/stratum\.jhx\.app\/"/);
  assert.match(deployment, /- host: stratum\.jhx\.app\n[\s\S]*?name: iuna-pool-stats\n\s*port:\n\s*number: 3334\n/);
  assert.doesNotMatch(deployment.match(/\n  name: iuna\n[\s\S]*?\n---/)[0], /3334/);
  assert.match(content('nginx.conf'), /location = \/pool\.html \{\s*return 404;/);
  assert.doesNotMatch(downloads, /iuna-mainnet-candidate/);
  assert.match(downloads, /Release v\$\{IUNA_VERSION\}/);
  assert.match(downloads, /<tbody data-download-rows>/);
  // The release rows are written at build time; the page runs no script of its own.
  assert.doesNotMatch(downloads, /<script/);
  for (const file of ['linux-x86_64.tar.gz', 'linux-aarch64.tar.gz', 'macos-aarch64-desktop.app.zip', 'windows-x86_64-desktop-setup.exe']) {
    assert.match(content('scripts/render_downloads_page.py'), new RegExp(`"${file.replace(/\./g, '\\.')}"`));
  }
  assert.match(content('Dockerfile'), /render_downloads_page\.py[\s\\]+\/site\/downloads\.html \/site\/downloads "\$version" \/site\/downloads\/index\.html/);
});

test('the downloads page build writes one row per release file present', () => {
  const { execFileSync } = require('node:child_process');
  const { mkdtempSync, mkdirSync, rmSync, writeFileSync } = require('node:fs');
  const { tmpdir } = require('node:os');
  const root = mkdtempSync(join(tmpdir(), 'iuna-downloads-page-'));
  const render = (version) => {
    execFileSync('python3', [
      join(__dirname, '..', 'scripts', 'render_downloads_page.py'),
      join(__dirname, '..', 'www', 'downloads.html'),
      join(root, 'downloads'),
      version,
      join(root, 'index.html'),
    ], { stdio: 'pipe' });
    return readFileSync(join(root, 'index.html'), 'utf8');
  };
  try {
    mkdirSync(join(root, 'downloads'));
    writeFileSync(join(root, 'downloads', 'iuna-v0.6.6-linux-x86_64.tar.gz'), Buffer.alloc(1572864));
    writeFileSync(join(root, 'downloads', 'iuna-v0.6.6-windows-x86_64-desktop-setup.exe'), 'x');
    // Another version's file and a signature are not release rows.
    writeFileSync(join(root, 'downloads', 'iuna-v0.6.5-linux-aarch64.tar.gz'), 'x');
    writeFileSync(join(root, 'downloads', 'iuna-v0.6.6-linux-x86_64.tar.gz.sig'), 'x');

    const page = render('v0.6.6');
    assert.doesNotMatch(page, /\$\{IUNA_VERSION\}/);
    assert.match(page, /Release v0\.6\.6/);
    const rows = page.slice(page.indexOf('<tbody data-download-rows>'), page.indexOf('</tbody>'));
    assert.deepEqual(
      [...rows.matchAll(/href="([^"]+)"/g)].map((match) => match[1]),
      ['/downloads/iuna-v0.6.6-windows-x86_64-desktop-setup.exe', '/downloads/iuna-v0.6.6-linux-x86_64.tar.gz'],
    );
    assert.match(rows, /<td class="size">1\.5 MB<\/td>/);
    assert.doesNotMatch(rows, /pending/);

    assert.match(render('0.6.7'), /class="pending">Release files have not been uploaded for this version yet\./);
    assert.throws(() => render('latest'));
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('the main site revalidates pages and assets on every visit', () => {
  const nginx = content('nginx.conf');
  const main = nginx.slice(0, nginx.indexOf('server_name wallet.getiuna.org'));
  for (const location of ['location / {', 'location /downloads/ {']) {
    const block = main.slice(main.indexOf(location), main.indexOf('}', main.indexOf(location)));
    assert.match(block, /add_header Cache-Control "no-cache" always;/, location);
  }
});

test('homepage keeps its calls to action and links to the live wallet host', () => {
  const html = content('www/index.html');
  const hero = html.slice(html.indexOf('<header class="hero">'), html.indexOf('</header>'));
  const nav = html.slice(html.indexOf('<nav class="nav"'), html.indexOf('</nav>'));

  assert.match(hero, />Download iuna<\/a>/);
  assert.match(hero, /discord\.gg\//);
  assert.doesNotMatch(html, /getting-started/i);
  for (const section of ['why', 'how', 'help', 'roadmap', 'faq']) {
    assert.match(nav, new RegExp(`href="#${section}"`));
    assert.match(html, new RegExp(`<section id="${section}"`));
  }
  assert.match(nav, /https:\/\/stats\.getiuna\.org\//);
  assert.doesNotMatch(hero, />Open wallet<\/a>/);
  assert.doesNotMatch(html, /wallet\.getiuna\.com/);
  assert.match(html, /https:\/\/wallet\.getiuna\.org\//);
  assert.doesNotMatch(html, /Temporary cost/);
});

test('desktop credentials cross into the node UI without entering request URLs', () => {
  const desktop = content('desktop/index.html');
  const nodeUi = content('www/assets/iuna-ui.js');

  assert.match(desktop, /desktop_operator_token/);
  assert.match(desktop, /#operator-token=/);
  assert.match(nodeUi, /location\.hash/);
  assert.match(nodeUi, /sessionStorage\.setItem\(["']iunaOperatorToken["']/);
  assert.match(nodeUi, /history\.replaceState/);
});

test('the desktop launcher counts seconds, not polls, while it waits for the node', async () => {
  const desktop = content('desktop/index.html');
  const script = desktop.slice(desktop.lastIndexOf('<script>') + 8, desktop.lastIndexOf('</script>'));
  let now = 1_000_000;
  const timers = [];
  const statusEl = { textContent: '', classList: { add() {} } };
  vm.runInNewContext(script, {
    Date: { now: () => now },
    document: { getElementById: () => statusEl },
    window: {
      __TAURI__: { core: { invoke: async () => null } },
      setTimeout: (callback, delay) => timers.push([callback, delay]),
      location: { replace() {} },
    },
  });
  const poll = async () => {
    await new Promise((resolve) => setImmediate(resolve));
    const [callback, delay] = timers.shift();
    now += delay;
    callback();
  };

  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(statusEl.textContent, 'Waiting for http://127.0.0.1:8080/ (0 s)');
  for (let index = 0; index < 10; index += 1) await poll();
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(timers[0][1], 300);
  assert.equal(statusEl.textContent, 'Waiting for http://127.0.0.1:8080/ (3 s)');
});

test('the node UI sends the operator token only with management POSTs', () => {
  const nodeUi = content('www/assets/iuna-ui.js');

  assert.match(nodeUi, /fetch\(path, \{ headers: this\.headers\(\), cache: "no-store", signal \}\)/);
  assert.match(nodeUi, /method: "POST",\s*headers: this\.headers\(true\)/);
  assert.match(nodeUi, /if \(!management\) return headers;\s*const token = this\.storedOperatorToken\(\);/);
});

test('only the bundled launcher can read the desktop operator token', () => {
  const launcher = JSON.parse(content('src-tauri/capabilities/desktop-launcher.json'));
  const shared = JSON.parse(content('src-tauri/capabilities/default.json'));

  assert.match(content('src-tauri/build.rs'), /"desktop_operator_token"/);
  assert.deepEqual(launcher.permissions, ['allow-desktop-operator-token']);
  assert.equal(launcher.local, true);
  assert.equal(launcher.remote, undefined);
  assert.ok(!shared.permissions.includes('allow-desktop-operator-token'));
  assert.ok(!JSON.stringify(shared.permissions).includes('shell:allow-execute'));
});

test('the desktop launcher trusts its own node instead of any server on the port', () => {
  const desktop = content('desktop/index.html');
  const shell = content('src-tauri/src/main.rs');
  const node = content('src/main.rs');

  assert.doesNotMatch(desktop, /fetch\(/);
  assert.match(shell, /const NODE_READY_LINE: &str = "operator API: http:\/\/127\.0\.0\.1:8080\/api\/status";/);
  assert.match(node, /http_addr: "127\.0\.0\.1:8080"/);
  assert.match(node, /println!\("operator API: http:\/\/\{http_addr\}\/api\/status"\);/);
  assert.ok(node.indexOf('println!("operator API:') > node.indexOf('TcpListener::bind(options.http_addr)'));
});

test('node UI restores the signed desktop update flow', async () => {
  const calls = [];
  const window = {
    location: { hash: '', pathname: '/', search: '' },
    __TAURI__: {
      core: {
        invoke: async (command) => {
          calls.push(command);
          return command === 'check_desktop_update' ? '0.5.0' : null;
        },
      },
    },
  };
  vm.runInNewContext(content('www/assets/iuna-ui.js'), {
    window,
    fetch: async () => ({
      ok: true,
      json: async () => ({ version: '0.5.0', url: 'https://getiuna.org/downloads/' }),
    }),
    clearTimeout: () => {},
    setTimeout: () => 1,
  });
  const app = window.iunaApp();
  app.status = { app_version: '0.4.70' };
  app.notify = () => {};

  await app.checkLatestRelease();
  assert.equal(app.appVersionLabel(), 'v0.4.70');
  assert.equal(app.updateAvailable(), true);
  assert.equal(app.latestRelease.desktopReady, true);
  await app.openLatestRelease();
  assert.equal(app.desktopUpdateModalOpen, true);
  await app.installDesktopUpdate();
  assert.deepEqual(calls, ['check_desktop_update', 'install_desktop_update']);

  const html = content('www/node.html');
  assert.match(html, /class="version-panel"/);
  assert.match(html, /Install and restart/);
});

test('node UI offers an available update once at launch, after other dialogs', async () => {
  const release = (version) => async () => ({ ok: true, json: async () => ({ version, url: 'https://getiuna.org/downloads/' }) });
  const desktop = { location: { hash: '', pathname: '/', search: '' }, __TAURI__: { core: { invoke: async () => '0.5.0' } } };
  vm.runInNewContext(content('www/assets/iuna-ui.js'), { window: desktop, fetch: release('0.5.0'), clearTimeout: () => {}, setTimeout: () => 1 });
  const desk = desktop.iunaApp();
  desk.notify = () => {};
  desk.startupDismissed = true;
  await desk.checkLatestRelease();
  desk.offerStartupUpdate();
  assert.equal(desk.desktopUpdateModalOpen, false, 'waits for the node to name its version');
  desk.status = { app_version: '0.4.70' };
  desk.showLogin = true;
  desk.setupReady = true;
  desk.offerStartupUpdate();
  assert.equal(desk.desktopUpdateModalOpen, false, 'waits while the login dialog is open');
  desk.showLogin = false;
  desk.offerStartupUpdate();
  assert.equal(desk.desktopUpdateModalOpen, true, 'the desktop app opens its install dialog');
  desk.desktopUpdateModalOpen = false;
  desk.offerStartupUpdate();
  assert.equal(desk.desktopUpdateModalOpen, false, 'only once per launch');

  const { app: browser, messages } = nodeApp({ fetch: release('0.5.0') });
  browser.status = { app_version: '0.4.70' };
  await browser.checkLatestRelease();
  browser.offerStartupUpdate();
  assert.match(messages.at(-1).message, /v0\.5\.0 is available/);

  const { app: current, messages: none } = nodeApp({ fetch: release('0.4.70') });
  current.status = { app_version: '0.4.70' };
  await current.checkLatestRelease();
  current.offerStartupUpdate();
  assert.equal(none.length, 0, 'an up-to-date app says nothing');
  assert.equal(current.startupUpdateOffered, true);
});

test('node UI preserves the product screens while using the canonical protocol', () => {
  const html = content('www/node.html');
  const controller = content('www/assets/iuna-ui.js');
  const combined = `${html}\n${controller}`;

  for (const expected of [
    'Initial Setup',
    'Dashboard',
    'Wallet',
    'Heartbeat mining',
    'P2P',
    'Heartbeat chain',
    'Ledger chain',
    'Metrics',
    'Settings',
    'Proof of Work',
    'Worker threads',
    'Proof of Expenditure',
    'Create your wallet',
    'Connected nodes',
    'Block details',
    'Heartbeat ticket purchases',
    'Ledger transactions',
    'No activity to chart yet',
  ]) {
    assert.match(combined, new RegExp(expected));
  }

  assert.match(html, /target every 60 seconds/);
  assert.match(html, /target every 10 Heartbeats/);
  assert.match(html, /step="0\.00000001"/);
  assert.match(controller, /filter\(\(block\) => block\.has_ledger_block\)/);
  assert.match(controller, /\/api\/blocks\/\$\{block\.block_hash\}/);
  assert.match(controller, /workers: this\.normalizedMiningWorkers\(\)/);
  assert.match(controller, /\/api\/ledger-mining/);
  assert.match(controller, /\/api\/mempool/);
  assert.match(controller, /observeActivitySentinel/);
  assert.match(html, /Automatic budget/);
  assert.match(html, /Insufficient funds/);
  assert.match(html, /Next ticket/);
  assert.match(html, /x-show="!status\.ledger_mining_enabled"/);
  assert.match(html, /x-show="status\.ledger_mining_enabled"/);
  assert.match(controller, /100_000_000/);
  assert.match(controller, /nextSetupStep/);
  assert.match(html, /toggle-switch/);
  assert.match(html, /PoW difficulty/);
  assert.doesNotMatch(html, />Quote</);
  assert.doesNotMatch(html, /PoW \/ SPoW|Heartbeat \/ Transaction/);
  assert.doesNotMatch(html, /Bootstrap peer|Non-listening node|Listening node/);
  assert.doesNotMatch(combined, /VDF|quantum|proof[- ]of[- ]burn|PoB|devnet-v2|protocol-v2/i);
});

test('node UI avoids Array.prototype.at for older QtWebEngine browsers', () => {
  const browserCode = [content('www/assets/iuna-ui.js'), content('www/node.html')].join('\n');
  assert.doesNotMatch(browserCode, /\.at\s*\(/);
});

test('mining explains and meters both kinds of mining power', () => {
  const { app } = nodeApp();
  app.status = {
    ledger_ticket_power: 25_000_000,
    active_ticket_weight: 100_000_000,
    next_ledger_reward: 5_000_000_000,
    ledger_target_heartbeats: 10,
    heartbeat_target_seconds: 60,
    heartbeat_mining_enabled: true,
    target: '0000003fffffffffffffffffffffffffffffffffffffffffffffffffffffffff',
  };
  app.heartbeats = [
    { height: 2, timestamp: 1060, interval_seconds: 60, ticket_weight: 25_000_000 },
    { height: 1, timestamp: 1000, interval_seconds: 60, ticket_weight: 10_000_000 },
  ];

  app.sampleLocalHashrate({ heartbeat_mining_enabled: true, heartbeat_hashes: 1_000 }, 1_000);
  assert.equal(app.powHashrateLabel(), 'Measuring…');
  app.sampleLocalHashrate({ heartbeat_mining_enabled: true, heartbeat_hashes: 5_601_000 }, 6_000);
  assert.equal(app.powHashrate(), 1_120_000);
  assert.equal(app.powHashrateLabel(), '1.12 MH/s');
  assert.equal(app.powHashrateScaleMax(), 2_000_000);
  assert.ok(app.powHashrateShare() > 50 && app.powHashrateShare() < 60);
  assert.equal(app.ledgerPower(), 25_000_000);
  assert.equal(app.ledgerPowerLabel(), '0.25 IUNA / Heartbeat');
  // A quarter of all weight wins a quarter of the one-in-ten Heartbeats that carry a Ledger block.
  assert.equal(app.ledgerWeightShare(), 0.25);
  assert.equal(app.percentLabel(app.ledgerWinChance()), '2.5%');
  assert.equal(app.ledgerExpectedWaitLabel(), '40 Heartbeats · ≈ 40 min');
  // 50 IUNA per Ledger block over 1 IUNA of weight per Heartbeat: 5 IUNA back per IUNA spent.
  assert.equal(app.ledgerReturnLabel(), '5.00 IUNA per IUNA');
  assert.equal(app.ledgerReturnState(), 'positive');
  // 2^32 hashes per Heartbeat at this target, found once a minute by the network.
  assert.equal(app.powWorkPerHeartbeat(), 67_108_864);
  assert.equal(app.hashrateLabel(app.powNetworkHashrate()), '1.12 MH/s');
  assert.equal(app.powShareLabel(), '100%');
  assert.equal(app.powExpectedWaitLabel(), '≈ 59 s');
  app.status = { ...app.status, ledger_ticket_power: 0, active_ticket_weight: 0 };
  assert.equal(app.ledgerExpectedWaitLabel(), 'No active tickets');
  assert.equal(app.ledgerReturnLabel(), 'No competition');
  app.status = { ...app.status, heartbeat_mining_enabled: false };
  app.sampleLocalHashrate({ heartbeat_mining_enabled: false, heartbeat_hashes: 5_601_000 }, 7_000);
  assert.equal(app.powHashrateLabel(), '0 H/s');

  const html = content('www/node.html');
  for (const copy of [
    '>Hashrate<',
    "This node's share of active ticket weight",
    'Chance per Heartbeat',
    'Expected return',
    'Expected time to a Heartbeat',
    'CPU workers try hashes',
  ]) assert.match(html, new RegExp(copy));
  assert.match(html, /class="mining-meter"/);
  assert.match(html, /class="mining-meter ledger"/);
  assert.match(html, /\.info-popover \{[^}]*letter-spacing: normal; text-transform: none;/);
  assert.equal(html.match(/class="info-details" @click\.outside="\$el\.open = false"/g)?.length, 10);
});

test('node UI converts IUNA amounts at consensus precision', () => {
  const window = {};
  vm.runInNewContext(content('www/assets/iuna-ui.js'), { window });
  const app = window.iunaApp();

  assert.equal(app.parseAmount('1.00000001'), 100_000_001);
  assert.equal(app.amountLabel(100_000_001), '1.00000001');
  assert.throws(() => app.parseAmount('0.000000001'));
});

test('initial setup can be completed without trapping a read-only wallet', () => {
  const values = new Map();
  const window = { location: { hash: '', pathname: '/', search: '' } };
  const localStorage = {
    getItem: (key) => values.get(key) ?? null,
    setItem: (key, value) => values.set(key, value),
  };
  vm.runInNewContext(content('www/assets/iuna-ui.js'), {
    window,
    localStorage,
    clearTimeout: () => {},
    setTimeout: () => 1,
  });
  const app = window.iunaApp();
  app.status = { wallet_unlocked: false, node_instance_id: '00112233445566778899aabbccddeeff' };
  app.setTab = (tab) => { app.tab = tab; };

  app.nextSetupStep();
  app.nextSetupStep();
  app.nextSetupStep();
  assert.equal(app.setupStep, 3);
  app.completeSetup();

  assert.equal(values.get('iunaSetupComplete:00112233445566778899aabbccddeeff'), 'true');
  assert.equal(app.showSetup, false);
  assert.equal(app.tab, 'dashboard');
});

test('initial setup completion is remembered per node data directory', () => {
  const { app } = nodeApp();
  app.status = { node_instance_id: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' };
  app.completeSetup();
  assert.equal(app.setupCompleted(), true);

  app.status.node_instance_id = 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb';
  assert.equal(app.setupCompleted(), false);
});

test('unlocking closes the login even when the following refresh fails', async () => {
  const { app } = nodeApp();
  app.setupReady = true;
  app.showSetup = false;
  app.status = { wallet_exists: true, wallet_unlocked: false };
  app.syncLoginVisibility();
  assert.equal(app.showLogin, true);
  app.postJson = async () => ({ created: false, public_key: '11'.repeat(32) });
  app.refresh = async () => {};
  app.notify = () => {};
  app.walletAccess.password = 'correct horse battery';

  await app.accessWallet();

  assert.equal(app.showLogin, false);
  assert.equal(app.status.wallet_unlocked, true);
});

test('an existing locked wallet opens the login modal after restart', () => {
  const { app } = nodeApp();
  app.setupReady = true;
  app.showSetup = false;
  app.status = {
    wallet_exists: true,
    wallet_unlocked: false,
  };
  app.syncLoginVisibility();
  assert.equal(app.showLogin, true);
  assert.equal(app.shortcutsAvailable(), false);
  assert.equal(app.walletNeedsCreation(), false, 'a locked wallet is known to exist without its public key');

  app.status.wallet_unlocked = true;
  app.syncLoginVisibility();
  assert.equal(app.showLogin, false);

  const html = content('www/node.html');
  assert.match(html, /id="login-title">Unlock iuna/);
  assert.match(html, /class="setup-modal login-modal"/);
  assert.match(html, /class="setup-overlay login-overlay"/);
  assert.match(html, /\.login-overlay \{ padding: 40px 22px; overflow-y: auto; \}/);
  assert.match(html, /\.login-modal \{ width: min\(340px, 100%\); max-height: calc\(100vh - 80px\); \}/);
  assert.match(html, /\.login-modal h1 \{ margin-bottom: 22px; \}/);
  assert.match(html, /\.login-form label \{ gap: 8px; \}/);
  assert.match(html, /class="login-form"/);
  assert.match(html, /x-ref="loginPassword"/);
  assert.match(html, /autocomplete="current-password"/);
});

test('wallet setup requires recovery phrase verification', () => {
  const window = { location: { hash: '', pathname: '/', search: '' } };
  vm.runInNewContext(content('www/assets/iuna-ui.js'), {
    window,
    clearTimeout: () => {},
    setTimeout: () => 1,
    crypto: globalThis.crypto,
  });
  const app = window.iunaApp();
  app.setupStep = 2;
  app.status = { wallet_unlocked: true };
  app.walletAccess.recoveryPhrase = Array.from({ length: 24 }, (_, index) => `word${index + 1}`).join(' ');
  app.notify = () => {};

  assert.equal(app.canContinueSetup(), false);
  app.startRecoveryCheck();
  const indices = [...app.walletAccess.confirmationIndices];
  assert.equal(new Set(indices).size, 3);
  assert.ok(indices.every((index) => index >= 1 && index <= 24));
  const answers = indices.map((index) => `word${index}`);
  app.walletAccess.confirmationWords = [answers[0], answers[1], 'wrong'];
  app.verifyRecoveryPhrase();
  assert.equal(app.canContinueSetup(), false);

  app.walletAccess.confirmationWords = answers;
  app.verifyRecoveryPhrase();
  assert.equal(app.canContinueSetup(), true);
  assert.equal(app.walletAccess.recoveryPhrase, '');
});

// Builds the node UI component outside the browser with only the globals each test needs.
function nodeApp(globals = {}) {
  const values = new Map();
  const window = { location: { hash: '', pathname: '/', search: '' } };
  vm.runInNewContext(content('www/assets/iuna-ui.js'), {
    window,
    localStorage: { getItem: (key) => values.get(key) ?? null, setItem: (key, value) => values.set(key, value) },
    navigator: { platform: 'MacIntel' },
    crypto: globalThis.crypto,
    BigInt,
    clearTimeout: () => {},
    setTimeout: () => 1,
    ...globals,
  });
  const app = window.iunaApp();
  const setTab = app.setTab.bind(app);
  const messages = [];
  app.notify = (message, kind = 'success') => messages.push({ message, kind });
  app.$nextTick = () => {};
  app.$refs = {};
  app.setTab = (tab) => { app.tab = tab; };
  // Most tests drive screens directly, without a node status behind the startup screen.
  app.startupDismissed = true;
  return { app, messages, setTab, values };
}

test('transfers are only signed after review, within the spendable balance', () => {
  const { app, messages } = nodeApp();
  app.status = { management_enabled: true, wallet_unlocked: true, wallet_spendable_balance: 100_000_000 };
  app.transfer.recipient = 'not-a-key';
  app.transfer.amount = '0.5';
  app.reviewTransaction();
  assert.equal(app.pendingTransfer, null);
  assert.match(messages.at(-1).message, /64-character/);

  app.transfer.recipient = 'AB'.repeat(32);
  app.transfer.amount = '1';
  app.reviewTransaction();
  assert.equal(app.pendingTransfer, null, 'amount plus fee may not exceed the spendable balance');

  app.useMaximumAmount();
  assert.equal(app.transfer.amount, '0.99999');
  app.reviewTransaction();
  assert.deepEqual({ ...app.pendingTransfer }, { recipient: 'ab'.repeat(32), amount: 99_999_000, fee: 1_000, remaining: 0 });

  app.handleKeydown({ key: 'Escape' });
  assert.equal(app.pendingTransfer, null);
});

test('transfers stay within what one transaction can spend', () => {
  const { app, messages } = nodeApp();
  app.status = {
    management_enabled: true,
    wallet_unlocked: true,
    wallet_spendable_balance: 500_000_000,
    wallet_transfer_limit: { inputs: 3850, value: 300_000_000, minimum_fee: 524 },
  };
  app.transfer.recipient = 'ab'.repeat(32);
  app.transfer.fee = '0.00000001';
  app.useMaximumAmount();
  assert.equal(app.transfer.fee, '0.00000524', 'Max raises the fee to the relay minimum');
  assert.equal(app.transfer.amount, '2.99999476');
  assert.ok(messages.some(({ message }) => /at most 3850 outputs/.test(message)));
  app.reviewTransaction();
  assert.equal(app.pendingTransfer.amount + app.pendingTransfer.fee, 300_000_000);

  app.pendingTransfer = null;
  app.transfer.amount = '3';
  app.reviewTransaction();
  assert.equal(app.pendingTransfer, null);
  assert.match(messages.at(-1).message, /at most 3850 outputs, holding 3 IUNA/);
});

test('command-number shortcuts open sidebar screens only when no dialog is open', () => {
  const { app } = nodeApp();
  let prevented = 0;
  const press = (extra) => app.handleKeydown({ key: '3', code: 'Digit3', metaKey: true, preventDefault: () => { prevented += 1; }, ...extra });
  press();
  assert.equal(app.tab, 'mining');
  press({ shiftKey: true, code: 'Digit2', key: '2' });
  assert.equal(app.tab, 'mining', 'modified shortcuts are ignored');
  app.pendingTransfer = { recipient: '', amount: 1, fee: 1 };
  press({ code: 'Digit1', key: '1' });
  assert.equal(app.tab, 'mining', 'shortcuts are disabled behind the confirm dialog');
  assert.equal(prevented, 1);
});

test('the pool screen saves its fee in basis points and reports what the node does', async () => {
  const { app, messages } = nodeApp();
  app.handleKeydown({ key: '4', code: 'Digit4', metaKey: true, preventDefault: () => {} });
  assert.equal(app.tab, 'pool');
  assert.equal(app.pageTitle('pool'), 'Pool');

  const posted = [];
  const view = (overrides) => ({
    enabled: true, port: 3333, mode: 'solo', fee_basis_points: 150, payout_threshold: 100_000_000, daily_payout_limit: 100_000_000_000,
    listening: '0.0.0.0:3333', error: null, work_error: null, activation_height: 100,
    network_difficulty: 0.5, hashrate: 0, miners: [], blocks: [], owed: 0, accounts: [], payouts: [],
    payout_error: null, ...overrides,
  });
  app.postJson = async (path, body) => {
    posted.push({ path, body });
    return view({ mode: body.mode, fee_basis_points: body.fee_basis_points, payout_threshold: body.payout_threshold, daily_payout_limit: body.daily_payout_limit });
  };
  app.applyPool(view({ enabled: false, fee_basis_points: 0 }));
  app.poolForm.feePercent = '1,25';
  await app.savePool(true);
  assert.deepEqual(JSON.parse(JSON.stringify(posted)), [{ path: '/api/pool', body: { enabled: true, port: 3333, mode: 'solo', fee_basis_points: 125, payout_threshold: 100_000_000, daily_payout_limit: 100_000_000_000, stats_port: null } }]);
  assert.equal(app.poolFeeLabel(), '1.25%');
  app.applyPool(view({ enabled: false, fee_basis_points: 125 }));
  for (const fee of ['-1', '100.01', '0.001', 'x', '', '  ']) {
    app.poolForm.feePercent = fee;
    app.poolForm.enabled = true;
    await app.savePool(true);
    assert.equal(app.poolForm.enabled, false, `the switch goes back after refusing ${JSON.stringify(fee)}`);
  }
  assert.equal(posted.length, 1, 'invalid fees are not sent');
  assert.equal(messages.filter((message) => message.kind === 'error').length, 6);

  app.status = { heartbeat_height: 98 };
  app.applyPool(view());
  assert.equal(app.poolActivationPending(), true);
  assert.equal(app.poolStateLabel(), 'Waiting for work');
  assert.match(app.poolActivationLabel(), /Heartbeat 100/);
  app.status = { heartbeat_height: 99 };
  assert.equal(app.poolActivationPending(), false);
  assert.equal(app.poolStateLabel(), 'Open');
  app.applyPool(view({ miners: [{ id: 1 }] }));
  assert.equal(app.poolStateLabel(), 'Mining');
  app.applyPool(view({ listening: null, error: 'cannot open port 3333: in use' }));
  assert.equal(app.poolStateLabel(), 'Not listening');
  assert.equal(app.poolStateClass(), 'bad');
  app.applyPool(view({ enabled: false }));
  assert.equal(app.poolStateLabel(), 'Closed');

  // FPPS sends its mode and threshold, and refuses a threshold below 0.01 IUNA.
  assert.equal(app.poolModeLabel(), 'Solo');
  assert.equal(app.poolPaysPerShare(), false);
  app.poolForm.feePercent = '2';
  app.poolForm.mode = 'fpps';
  for (const threshold of ['0.009', 'x', '']) {
    app.poolForm.threshold = threshold;
    await app.savePool(true);
  }
  assert.equal(posted.length, 1, 'invalid thresholds are not sent');
  app.poolForm.threshold = '0,5';
  await app.savePool(true);
  assert.deepEqual(JSON.parse(JSON.stringify(posted.at(-1).body)), { enabled: true, port: 3333, mode: 'fpps', fee_basis_points: 200, payout_threshold: 50_000_000, daily_payout_limit: 100_000_000_000, stats_port: null });
  assert.equal(app.poolModeLabel(), 'FPPS');
  assert.equal(app.poolPaysPerShare(), true);
  assert.equal(app.poolForm.threshold, '0.5');
  // An empty daily limit is none; one too small to pay anybody is not sent.
  for (const limit of ['0.009', 'x']) {
    app.poolForm.dailyLimit = limit;
    await app.savePool(true);
  }
  assert.equal(posted.length, 2, 'invalid daily limits are not sent');
  app.poolForm.dailyLimit = ' ';
  await app.savePool(true);
  assert.equal(posted.at(-1).body.daily_payout_limit, null);
  assert.equal(app.poolForm.dailyLimit, '');
  // Held payouts are released per address or all at once.
  await app.releasePoolPayouts('ab'.repeat(32));
  await app.releasePoolPayouts();
  assert.deepEqual(JSON.parse(JSON.stringify(posted.slice(-2))), [
    { path: '/api/pool/release', body: { address: 'ab'.repeat(32) } },
    { path: '/api/pool/release', body: { address: null } },
  ]);
  // The status page has a port of its own; an empty field switches it off.
  const sent = posted.length;
  for (const port of ['0', '65536', '1.5', '3333', '3334e']) {
    app.poolForm.statsPort = port;
    await app.savePool(true);
  }
  assert.equal(posted.length, sent, 'invalid status page ports are not sent');
  app.poolForm.statsPort = '3334';
  await app.savePool(true);
  assert.equal(posted.at(-1).body.stats_port, 3334);
  app.applyPool(view({ stats_port: 3334 }));
  assert.equal(app.poolForm.statsPort, '3334');
  assert.match(app.poolStatsUrl(), /^http:\/\/.*:3334\/$/);
  // Back in solo mode, the panel stays while miners are still owed.
  app.applyPool(view({ accounts: [{ address: 'ab'.repeat(32), unpaid: 5, paid: 0 }] }));
  assert.equal(app.poolForm.mode, 'solo');
  assert.equal(app.poolPaysPerShare(), true);

  assert.equal(app.poolPayoutStatusLabel('pending'), 'Pending');
  assert.equal(app.poolPayoutStatusLabel('dropped'), 'Dropped, owed again');

  assert.equal(app.shareDifficultyLabel(0.015625), '0.0156');
  assert.equal(app.shareDifficultyLabel(512), '512');
  assert.equal(app.shareDifficultyLabel(2_350_000), '2.4M');
});

test('mining controls separate manual tickets from continuous read-only state', async () => {
  const { app } = nodeApp();
  app.ticket.duration = 10;
  app.getJson = async (path) => ({
    duration: 10,
    recommended_budget: 250_000_000,
    automatic_budget: 300_000_000,
    other_active_ticket_weight: 100_000_000,
    current_minimum_budget: 200_000_000,
    path,
  });
  await app.quoteTicket();
  assert.equal(app.ticket.continuousQuote, app.ticket.quote);
  const cachedQuote = app.ticket.continuousQuote;
  await app.quoteContinuousTicket(true, false);
  assert.notEqual(app.ticket.continuousQuote, cachedQuote, 'continuous mode can force a fresh quote');

  app.status = { ledger_mining_enabled: true, heartbeat_height: 24, ledger_last_ticket_height: 20 };
  assert.match(app.ledgerMiningMessage(), /submits a ticket every 10 Heartbeats/);
  app.ticket.continuousQuote = {
    duration: 10,
    recommended_budget: 2_000_000,
    automatic_budget: 300_000_000,
    other_active_ticket_weight: 1_000_000,
    ledger_target_heartbeats: 10,
  };
  assert.equal(app.ledgerOtherTicketPower(), 1_000_000);
  assert.equal(app.ledgerOtherTicketPowerLabel(), '0.01');
  assert.equal(app.ledgerNextTicketLabel(), 'Heartbeat #30');
  app.status.heartbeat_height = 30;
  assert.equal(app.ledgerNextTicketLabel(), 'Due now');
  app.status.ledger_last_ticket_height = null;
  assert.equal(app.ledgerNextTicketLabel(), 'As soon as possible');

  app.status.ledger_mining_enabled = false;
  assert.match(app.ledgerMiningMessage(), /Submit a ticket manually above/);
});

test('automatic Ledger budget waits for a quote before showing competing weight', () => {
  const { app } = nodeApp();
  assert.equal(app.ledgerOtherTicketPower(), null);
  assert.equal(app.ledgerOtherTicketPowerLabel(), '…');
});

test('metrics use the median interval and per-block difficulty', () => {
  const { app } = nodeApp();
  const block = (height, timestamp, target) => ({ height, timestamp, target });
  const limit = '0000003f' + 'f'.repeat(56);
  const harder = '0000001f' + 'f'.repeat(56);
  app.status = { pow_limit: limit };
  // Genesis is excluded and one long outage does not move the median.
  app.heartbeats = [block(0, 0, limit), block(1, 1000, limit), block(2, 1060, limit), block(3, 1120, harder), block(4, 30000, harder), block(5, 30060, harder)];
  assert.equal(app.averageHeartbeatSeconds(), 60);
  const difficulty = app.chartSeries('difficulty').map((point) => point.y);
  assert.equal(difficulty[0], 1);
  assert.ok(Math.abs(difficulty.at(-1) - 2) < 0.01);
  assert.equal(app.chartBounds('interval').high, 600, 'outages are drawn capped at ten minutes');
});

test('metrics ranges and protocol charts use per-Heartbeat projection rows', () => {
  const { app, values } = nodeApp();
  const limit = '0000003f' + 'f'.repeat(56);
  app.status = { pow_limit: limit };
  app.metricsRows = [
    { height: 2, timestamp: 1060, interval_seconds: 60, target: limit, ledger_transaction_count: 3, cumulative_ledger_transactions: 9, chain_bytes: 900, heartbeat_bytes: 450, active_tickets: 2, ticket_weight: 20, minted: 200, utxos: 7, tracked_tickets: 4, ledger_blocks: 1 },
    { height: 1, timestamp: 1000, interval_seconds: 60, target: limit, ledger_transaction_count: 1, cumulative_ledger_transactions: 6, chain_bytes: 450, heartbeat_bytes: 450, active_tickets: 1, ticket_weight: 10, minted: 100, utxos: 5, tracked_tickets: 2, ledger_blocks: 0 },
  ];
  assert.equal(app.metricsPath(), '/api/metrics?limit=100');
  app.refreshMetrics = () => {};
  app.setMetricsRange(1000);
  assert.equal(app.metricsPath(), '/api/metrics?limit=1000');
  assert.equal(values.get('iunaMetricsRange'), '1000');
  app.setMetricsRange('all');
  assert.equal(app.metricsPath(), '/api/metrics');
  assert.equal(app.chartSeries('transactions').map((point) => point.y).join(','), '6,9');
  assert.equal(app.chartSeries('ticketBudget').map((point) => point.y).join(','), '10,20');
  assert.equal(app.chartSeries('chainBytes').at(-1).y, 900);
  assert.equal(app.chartSeries('supply').at(-1).y, 200);
  assert.equal(app.chartSeries('utxos').at(-1).y, 7);
  assert.equal(app.metricsCharts().length, 10);

  const html = content('www/node.html');
  for (const copy of ['Last 100', 'Last 1000', 'Total IUNA supply']) {
    assert.match(html, new RegExp(copy));
  }
  const controller = content('www/assets/iuna-ui.js');
  for (const copy of ['Cumulative ledger transactions', 'Compact chain size', 'Mining tickets', 'Ticket budget', 'UTXO set size']) {
    assert.match(controller, new RegExp(copy));
  }
  assert.doesNotMatch(controller, /per Heartbeat/);
});

test('leaving Metrics cancels its pending render work before opening Chain', async () => {
  const { app, setTab } = nodeApp({ AbortController });
  let aborted = false;
  let resolveMetrics;
  app.tab = 'metrics';
  app.getJson = (_path, signal) => new Promise((resolve, reject) => {
    resolveMetrics = resolve;
    signal.addEventListener('abort', () => {
      aborted = true;
      const error = new Error('aborted');
      error.name = 'AbortError';
      reject(error);
    });
  });

  const request = app.refreshMetrics();
  assert.equal(app.metricsBusy, true);
  setTab('chain');
  resolveMetrics([{ height: 1 }]);
  await request;

  assert.equal(aborted, true);
  assert.equal(app.tab, 'chain');
  assert.equal(app.metricsBusy, false);
  assert.equal(app.metricsRows.length, 0);
});

test('large metrics ranges cache calculations and only draw useful SVG detail', () => {
  const { app } = nodeApp();
  const limit = '0000003f' + 'f'.repeat(56);
  app.status = { pow_limit: limit };
  app.metricsRows = Array.from({ length: 5_000 }, (_, index) => ({
    height: 5_000 - index,
    timestamp: 1_000 + (5_000 - index) * 60,
    interval_seconds: index === 2_500 ? 600 : 60,
    target: limit,
    chain_bytes: index * 100,
  }));

  const series = app.chartSeries('interval');
  assert.equal(app.chartSeries('interval'), series, 'the projected series is reused');
  const displayed = app.chartDisplaySeries('interval');
  assert.ok(displayed.length <= 300, `expected at most 300 SVG points, got ${displayed.length}`);
  assert.ok(displayed.some((point) => point.y === 600), 'bucket extrema preserve short spikes');
  assert.equal(app.chartPolyline('interval'), app.chartPolyline('interval'), 'the SVG projection is reused');
  assert.equal(app.averageHeartbeatSeconds(), 60, 'statistics still use all selected Heartbeats');
});

test('metric axes use round ticks and compact labels', () => {
  const { app } = nodeApp();
  app.metricsRows = [
    { height: 2, chain_bytes: 987, minted: 12_345_678_900 },
    { height: 1, chain_bytes: 123, minted: 10_000_000_000 },
  ];

  assert.equal(app.chartTicks('chainBytes').join(','), '1000,500,0');
  assert.equal(app.chartAxisValueLabel('chainBytes', 1_536), '1.5KiB');
  assert.equal(app.chartAxisValueLabel('chainBytes', 500_000_000), '477MiB');
  assert.equal(app.chartAxisValueLabel('supply', 12_345_678_900), '123.46');
  assert.equal(app.chartAxisValueLabel('transactions', 1_500_000), '1.5M');
  assert.equal(app.chartAxisValueLabel('difficulty', 1.2345), '1.23×');
  assert.match(app.chartGridPath('chainBytes'), /^M6 /);

  const html = content('www/node.html');
  assert.match(html, /chartAxisValueLabel\(chart\.kind, tick\)/);
  assert.match(html, /chartGridPath\(chart\.kind\)/);
});

test('the dashboard strip shows the next and newest 60 Heartbeats and opens each on its own rail', () => {
  const { app } = nodeApp();
  const mine = 'ab'.repeat(32);
  app.status = { wallet_public_key: mine.toUpperCase() };
  app.heartbeats = Array.from({ length: 100 }, (_, index) => ({
    height: 100 - index,
    block_hash: `hash-${100 - index}`,
    timestamp: 0,
    has_ledger_block: (100 - index) % 10 === 0,
    miner_public_key: index === 3 ? mine : 'cd'.repeat(32),
  }));
  const strip = app.dashboardHeartbeats();
  assert.equal(strip.length, 60);
  assert.equal(strip[0].height, 100, 'newest first');
  assert.equal(strip.at(-1).height, 41, 'oldest last');
  assert.equal(app.minedByWallet(app.heartbeats[3]), true, 'keys compare case-insensitively');
  assert.equal(app.minedByWallet(app.heartbeats[0]), false);
  app.status = {};
  assert.equal(app.minedByWallet({ miner_public_key: '' }), false, 'no wallet mines nothing');
  assert.match(app.pulseTitle(app.heartbeats[0]), /^Heartbeat #100 · .* · Ledger block$/);

  const selected = [];
  app.setChainView = (chain) => { app.chainView = chain; };
  app.selectBlock = async (block, chain) => { selected.push([block.height, chain]); app.selectedBlock = block; app.selectedBlockChain = chain; };
  app.openPulseBlock(app.heartbeats[5]);
  assert.equal(app.tab, 'chain');
  assert.equal(app.chainView, 'heartbeat');
  app.openPulseBlock(app.heartbeats[5]);
  assert.deepEqual(selected, [[95, 'heartbeat']], 'a second click keeps the selection instead of toggling it off');

  app.status.ledger_blocks = 10;
  app.ledgerBlocks = app.heartbeats.filter((block) => block.has_ledger_block).map((block, index) => ({ ...block, ledger_height: 10 - index }));
  app.openPulseBlock(app.heartbeats[10]);
  assert.equal(app.chainView, 'ledger', 'a Ledger bar opens the Ledger rail');
  assert.deepEqual(selected.at(-1), [90, 'ledger']);
  assert.equal(app.selectedBlock.ledger_height, 9, 'the Ledger entry is selected, not the bare Heartbeat');

  const html = content('www/node.html');
  const dashboard = html.slice(html.indexOf('<section class="dashboard"'), html.indexOf(`<section x-show="tab === 'wallet'">`));
  assert.match(dashboard, /x-for="block in dashboardHeartbeats\(\)"/);
  assert.match(dashboard, /class="pulse-strip" aria-hidden="true">\s*<span class="pulse-next"/, 'the Heartbeat being searched sits left of the newest');
  assert.match(dashboard, /tabindex="-1" class="pulse-bar"/, 'bars stay out of the tab order; Open Chain is the keyboard path');
});

test('the accent color is chosen in Settings and remembered', () => {
  const { app, values } = nodeApp();
  assert.equal(app.accent, 'orange', 'Orange is the default in the light theme');
  assert.deepEqual(Array.from(app.accentOptions(), (option) => option.id), ['lime', 'orange', 'magenta', 'cobalt', 'bone']);
  app.setAccent('cobalt');
  assert.equal(app.accent, 'cobalt');
  assert.equal(values.get('iunaAccent'), 'cobalt');
  app.setAccent('purple');
  assert.equal(app.accent, 'cobalt', 'unknown accents are ignored');
  values.set('iunaAccent', 'lime');
  assert.equal(nodeApp({ localStorage: { getItem: (key) => values.get(key) ?? null, setItem: () => {} } }).app.accent, 'lime');
  values.set('iunaAccent', 'nonsense');
  assert.equal(nodeApp({ localStorage: { getItem: (key) => values.get(key) ?? null, setItem: () => {} } }).app.accent, 'orange');

  const html = content('www/node.html');
  assert.match(html, /:data-accent="option\.id" :aria-pressed="accent === option\.id" @click="setAccent\(option\.id\)"/);
  assert.match(html, /\.nav-shortcut \{ position: absolute;/, 'shortcut badges overlay the tab instead of widening it');
});

test('the light or dark theme is chosen in Settings, and System follows the OS', () => {
  const { app, values } = nodeApp();
  assert.equal(app.theme, 'system', 'System is the default');
  assert.deepEqual(Array.from(app.themeOptions(), (option) => option.id), ['system', 'light', 'dark']);
  app.setTheme('dark');
  assert.equal(app.theme, 'dark');
  assert.equal(values.get('iunaTheme'), 'dark');
  app.setTheme('sepia');
  assert.equal(app.theme, 'dark', 'unknown themes are ignored');

  // Before the first paint the resolved theme's stylesheet is enabled and the other disabled; System asks the OS.
  const documentElement = { dataset: {} };
  const sheets = { 'iuna-theme-light': { disabled: false }, 'iuna-theme-dark': { disabled: false } };
  const listeners = [];
  let prefersDark = true;
  const stored = new Map([['iunaTheme', 'system']]);
  nodeApp({
    document: { documentElement, getElementById: (id) => sheets[id] ?? null },
    localStorage: { getItem: (key) => stored.get(key) ?? null, setItem: (key, value) => stored.set(key, value) },
    matchMedia: () => ({ get matches() { return prefersDark; }, addEventListener: (_, listener) => listeners.push(listener) }),
  });
  assert.equal(documentElement.dataset.theme, 'dark');
  assert.deepEqual([sheets['iuna-theme-light'].disabled, sheets['iuna-theme-dark'].disabled], [true, false]);
  assert.equal(documentElement.dataset.accent, 'lime', 'lime is the dark default, as before');
  prefersDark = false;
  listeners.forEach((listener) => listener());
  assert.equal(documentElement.dataset.theme, 'light', 'System follows an OS change while the page is open');
  assert.deepEqual([sheets['iuna-theme-light'].disabled, sheets['iuna-theme-dark'].disabled], [false, true]);
  assert.equal(documentElement.dataset.accent, 'orange', 'orange is the light default');
  stored.set('iunaTheme', 'light');
  prefersDark = true;
  listeners.forEach((listener) => listener());
  assert.equal(documentElement.dataset.theme, 'light', 'a chosen theme ignores OS changes');
  stored.set('iunaAccent', 'cobalt');
  stored.set('iunaTheme', 'dark');
  listeners.forEach((listener) => listener());
  assert.equal(documentElement.dataset.accent, 'cobalt', 'a chosen accent applies in both themes');

  const html = content('www/node.html');
  const sheet = (id) => html.slice(html.indexOf(`<style id="iuna-theme-${id}">`), html.indexOf('</style>', html.indexOf(`<style id="iuna-theme-${id}">`)));
  for (const id of ['light', 'dark']) {
    for (const option of app.accentOptions()) {
      assert.match(sheet(id), new RegExp(`\\[data-accent="${option.id}"\\][^{]*\\{ --accent: #[0-9a-f]{6};`), `${id} defines ${option.id}`);
    }
  }
  assert.match(sheet('dark'), /--bg: #121310;/, 'the dark theme is the original console');
  assert.ok(html.indexOf('<script src="/assets/iuna-ui.js">') > html.indexOf('<style id="iuna-theme-dark">'), 'the script runs after both stylesheets exist');
  const setup = html.slice(html.indexOf('<div x-show="setupStep === 3">'), html.indexOf('<div class="setup-actions">', html.indexOf('<div x-show="setupStep === 3">')));
  assert.match(setup, /@click="setTheme\(option\.id\)"/, 'Initial Setup offers the theme');
  assert.match(setup, /@click="setAccent\(option\.id\)"/, 'Initial Setup offers the accent color');
  assert.equal(html.match(/@click="setTheme\(option\.id\)"/g).length, 2, 'and so does Settings');
});

test('Cmd+K opens a palette that finds screens, heights, hashes and contacts', async () => {
  const { app } = nodeApp();
  const key = (overrides) => ({ key: 'k', code: 'KeyK', metaKey: true, ctrlKey: false, altKey: false, shiftKey: false, preventDefault() {}, ...overrides });
  app.status = { heartbeat_height: 500, ledger_blocks: 50, wallet_receive_address: 'ee'.repeat(32) };
  app.heartbeats = [{ height: 500, block_hash: `abc123${'0'.repeat(58)}`, has_ledger_block: false, ledger_blocks: 50 }];
  app.contacts = [{ name: 'Alice', address: 'aa'.repeat(32) }];

  app.handleKeydown(key());
  assert.equal(app.palette.open, true);
  assert.equal(app.shortcutsAvailable(), false, 'number shortcuts pause while the palette is open');
  assert.ok(app.palette.results.some((result) => result.key === 'screen:wallet'), 'an empty query lists the screens');
  app.handleKeydown(key({ key: 'Escape', metaKey: false }));
  assert.equal(app.palette.open, false);

  const keys = (query) => Array.from(app.paletteLocalResults(query), (result) => result.key);
  assert.deepEqual(keys('42'), ['heartbeat:42', 'ledger:42']);
  assert.deepEqual(keys('#42'), ['heartbeat:42', 'ledger:42']);
  assert.deepEqual(keys('l 42'), ['ledger:42']);
  assert.deepEqual(keys('heartbeat 42'), ['heartbeat:42']);
  assert.deepEqual(keys('120'), ['heartbeat:120'], 'past the Ledger tip only the Heartbeat is offered');
  assert.deepEqual(keys('501'), [], 'past the tip nothing is offered');
  assert.deepEqual(keys('wal'), ['screen:wallet']);
  assert.deepEqual(keys('ali'), ['contact:' + 'aa'.repeat(32)]);
  assert.deepEqual(keys('abc123'), ['heartbeat:500'], 'a hash prefix matches loaded Heartbeats');
  assert.deepEqual(keys('bb'.repeat(32)), ['address:send:' + 'bb'.repeat(32), 'address:contact:' + 'bb'.repeat(32), 'address:copy:' + 'bb'.repeat(32)]);
  assert.deepEqual(keys('aa'.repeat(32)).slice(0, 1), ['contact:' + 'aa'.repeat(32)], 'a known address opens its contact');

  app.getJson = async (path) => {
    if (path.startsWith('/api/blocks/')) return { height: 77, block_hash: 'x', ledger: {} };
    const error = new Error('not found'); error.status = 404; throw error;
  };
  app.palette.query = 'cc'.repeat(32);
  await app.paletteSearch();
  assert.deepEqual(Array.from(app.palette.results.slice(0, 2), (result) => result.key), ['heartbeat:77', 'ledger-at:77'], 'a block hash is asked of the node first');
  assert.equal(app.palette.busy, false);
  app.getJson = async () => ({});
  assert.deepEqual(Array.from(await app.paletteHashResults('cc'.repeat(32))), [], 'an empty answer is neither a block nor a mempool item');

  const stale = [];
  app.getJson = () => new Promise((resolve) => { stale.push(resolve); });
  app.palette.query = 'dd'.repeat(32);
  const pending = app.paletteSearch();
  app.palette.query = 'wal';
  await app.paletteSearch();
  stale.forEach((resolve) => resolve({ height: 9 }));
  await pending;
  assert.deepEqual(Array.from(app.palette.results, (result) => result.key), ['screen:wallet'], 'a slow lookup never overwrites a newer query');
});

test('a Ledger number is found by bisecting Heartbeat heights, even on a long chain', async () => {
  const { app } = nodeApp();
  const tip = 10_000_000;
  // Ledger block N sits in Heartbeat 10N - 7, as `ledger_blocks` counts Ledger blocks up to each Heartbeat.
  const summary = (height) => ({ height, block_hash: `h${height}`, has_ledger_block: height % 10 === 3, ledger_blocks: Math.floor((height + 7) / 10) });
  const requests = [];
  app.getJson = async (path) => {
    requests.push(path);
    const before = Number(/before_height=(\d+)/.exec(path)[1]);
    return [summary(Math.min(before - 1, tip))];
  };
  app.status = { heartbeat_height: tip, ledger_blocks: summary(tip).ledger_blocks };
  app.heartbeats = [];
  const found = await app.ledgerHeartbeat(123_456);
  assert.equal(found.height, 1_234_553);
  assert.ok(requests.length <= Math.ceil(Math.log2(tip)) + 2, `${requests.length} lookups for ${tip} Heartbeats`);
  await assert.rejects(app.ledgerHeartbeat(summary(tip).ledger_blocks + 1), /was not found/);

  app.heartbeats = [summary(tip - 7)];
  requests.length = 0;
  assert.equal((await app.ledgerHeartbeat(summary(tip - 7).ledger_blocks)).height, tip - 7);
  assert.equal(requests.length, 0, 'a loaded Ledger block needs no lookup');

  const opened = [];
  app.openChainBlock = (block, chain) => opened.push([block.height, chain]);
  await app.openLedgerHeight(123_456);
  await app.openHeartbeatHeight(42);
  assert.deepEqual(opened, [[1_234_553, 'ledger'], [42, 'heartbeat']]);
});

test('Alpine starts the app once', () => {
  // Alpine 3 calls an x-data object's init() itself; an x-init calling it again doubles every
  // listener and poll, so a toggle such as Cmd+K would open and close in the same keypress.
  const html = content('www/node.html');
  assert.match(html, /<body x-data="iunaApp\(\)"/);
  assert.doesNotMatch(html, /x-init="init\(\)"/);
});

test('the palette stays out of other dialogs and never navigates late', async () => {
  const { app, messages } = nodeApp();
  const key = (overrides) => ({ key: 'k', code: 'KeyK', metaKey: true, ctrlKey: false, altKey: false, shiftKey: false, preventDefault() {}, ...overrides });
  app.status = { heartbeat_height: 100, ledger_blocks: 10 };
  app.heartbeats = [];
  app.contacts = [{ name: 'Alice', address: 'aa'.repeat(32) }];

  for (const dialog of ['contactModalOpen', 'desktopUpdateModalOpen']) {
    app[dialog] = true;
    app.handleKeydown(key());
    assert.equal(app.palette.open, false, `no palette over ${dialog}`);
    app[dialog] = false;
  }

  app.shortcutKeyHeld = true;
  app.handleKeydown(key());
  assert.equal(app.palette.open, true);
  assert.equal(app.shortcutKeyHeld, false, 'number badges hide under the palette');
  app.showLogin = true;
  app.closeModals();
  assert.equal(app.palette.open, false, 'Esc closes the palette even when the login is up');
  app.showLogin = false;

  assert.deepEqual(Array.from(app.paletteLocalResults('0x'), (result) => result.key).filter((key) => key.startsWith('contact:')), [], 'a bare 0x lists no contacts');
  assert.deepEqual(Array.from(app.paletteLocalResults('a'), (result) => result.key).filter((key) => key.startsWith('contact:')), ['contact:' + 'aa'.repeat(32)], 'a name still matches from one letter');
  assert.deepEqual(Array.from(app.paletteLocalResults('aaaaaa'), (result) => result.key).filter((key) => key.startsWith('contact:')), ['contact:' + 'aa'.repeat(32)]);

  let finish;
  app.getJson = () => new Promise((resolve) => { finish = resolve; });
  const opened = [];
  app.openChainBlock = (block, chain) => opened.push([block.height, chain]);
  app.tab = 'dashboard';
  const lookup = app.openLedgerHeight(5);
  assert.match(messages.at(-1).message, /Looking up Ledger block #5/);
  app.tab = 'wallet';
  finish([{ height: 43, block_hash: 'h43', has_ledger_block: true, ledger_blocks: 5 }]);
  await lookup.catch(() => {});
  assert.deepEqual(opened, [], 'a lookup that ends after the user moved on does not navigate');

  app.syncLedgerBlocks.call(Object.assign(app, { heartbeats: [{ height: 43, block_hash: 'h43', has_ledger_block: true, ledger_blocks: 5 }], status: { ledger_blocks: 9 } }));
  assert.equal(app.ledgerBlocks[0].ledger_height, 5, 'the node’s Ledger count wins over position');
  app.selectedBlock = { height: 43, block_hash: 'h43', ledger_height: 5 };
  app.selectedBlockChain = 'ledger';
  app.selectedBlockFollowsLatest = false;
  app.reconcileSelectedBlock();
  assert.equal(app.selectedBlock.ledger_height, 5, 'a Ledger selection keeps its number across a refresh');
});

test('a far block loads a window around it, and the rails mark and fill the gap', async () => {
  const { app } = nodeApp();
  const tip = 1_000_000;
  const summary = (height) => ({ height, block_hash: `h${height}`, has_ledger_block: height % 10 === 3, ledger_blocks: Math.floor((height + 7) / 10) });
  const page = (before, limit) => Array.from({ length: Math.min(limit, before) }, (_, index) => summary(before - 1 - index));
  const requests = [];
  app.getJson = async (path) => {
    requests.push(path);
    const before = Number(/before_height=(\d+)/.exec(path)[1]);
    return page(before, Number(/limit=(\d+)/.exec(path)[1]));
  };
  app.status = { heartbeat_height: tip, ledger_blocks: summary(tip).ledger_blocks };
  app.heartbeats = page(tip + 1, 100);
  app.syncLedgerBlocks();
  app.setChainView = (chain) => { app.chainView = chain; };
  app.selectBlock = async (block, chain) => { app.selectedBlock = block; app.selectedBlockChain = chain; };

  await app.openChainBlock(summary(13), 'ledger');
  assert.deepEqual(requests, ['/api/heartbeats?limit=100&before_height=64'], 'one page around the block, at any chain length');
  assert.ok(app.heartbeats.some((block) => block.block_hash === 'h13'), 'the block is on the rail');
  assert.equal(app.selectedBlock.ledger_height, 2, 'the Ledger entry from the rail is selected');
  const heights = Array.from(app.heartbeats, (block) => Number(block.height));
  assert.deepEqual(heights, [...heights].sort((left, right) => right - left), 'newest first');
  assert.equal(new Set(heights).size, heights.length, 'one block per height');

  const gapAt = app.heartbeats.findIndex((block) => block.height === 63);
  assert.equal(app.railGap('heartbeat', gapAt), (tip - 99) - 63 - 1, 'between the newest page and the window');
  assert.equal(app.railGapLabel('heartbeat', gapAt), `${(tip - 163).toLocaleString('en-US')} Heartbeats`);
  assert.equal(app.railGap('heartbeat', gapAt + 1), 0, 'neighbours inside a page leave no gap');
  const ledgerGapAt = app.ledgerBlocks.findIndex((block) => block.height === 63);
  assert.ok(app.railGap('ledger', ledgerGapAt) > 1000, 'the Ledger rail counts missing Ledger blocks');
  assert.match(app.railGapLabel('ledger', ledgerGapAt), /Ledger blocks$/);

  requests.length = 0;
  await app.loadRailGap('heartbeat', gapAt);
  assert.deepEqual(requests, [`/api/heartbeats?limit=100&before_height=${tip - 99}`], 'a gap fills from its newer side');
  assert.equal(app.railGap('heartbeat', app.heartbeats.findIndex((block) => block.height === 63)), (tip - 199) - 63 - 1);
});

test('rail windows stay ordered, canonical and late-proof', async () => {
  const { app } = nodeApp();
  const tip = 1_000_000;
  const summary = (height, hash = `h${height}`) => ({ height, block_hash: hash, has_ledger_block: height % 500 === 3, ledger_blocks: Math.floor((height + 497) / 500) });
  const page = (before, limit) => Array.from({ length: Math.max(0, Math.min(limit, before)) }, (_, index) => summary(before - 1 - index));
  let respond = async (path) => {
    const before = Number(/before_height=(\d+)/.exec(path)[1]);
    return page(before, Number(/limit=(\d+)/.exec(path)[1]));
  };
  app.getJson = (path) => respond(path);
  app.status = { heartbeat_height: tip, ledger_blocks: summary(tip).ledger_blocks };
  app.heartbeats = page(tip + 1, 100);
  app.syncLedgerBlocks();
  app.setChainView = (chain) => { app.chainView = chain; };
  app.selectBlock = async (block, chain) => { app.selectedBlock = block; app.selectedBlockChain = chain; };

  // An infinite-scroll page that lands after a window load is merged into order, not pushed.
  let releaseScroll;
  const scrollPage = new Promise((resolve) => { releaseScroll = resolve; });
  const plain = respond;
  respond = (path) => (path.includes(`before_height=${tip - 99}`) ? scrollPage.then(() => plain(path)) : plain(path));
  app.heartbeatPage.hasMore = true;
  const scrolling = app.loadMoreHeartbeats('heartbeat');
  await app.loadHeartbeatWindow(summary(13));
  releaseScroll();
  await scrolling;
  respond = plain;
  const heights = Array.from(app.heartbeats, (block) => Number(block.height));
  assert.deepEqual(heights, [...heights].sort((left, right) => right - left), 'still newest first');

  // After a reorg the node's block at that height is opened, not the stale one.
  const opened = await app.loadHeartbeatWindow(summary(5000, 'orphan'));
  assert.equal(opened.block_hash, 'h5000');
  assert.ok(!app.heartbeats.some((block) => block.block_hash === 'orphan'), 'an orphan never joins the rail');

  // A Ledger gap reveals the next older Ledger block in one click, however sparse they are.
  const ledgerGap = app.ledgerBlocks.findIndex((block, index) => app.railGap('ledger', index) > 0);
  const upper = app.ledgerBlocks[ledgerGap - 1];
  await app.loadRailGap('ledger', ledgerGap);
  assert.ok(app.ledgerBlocks.some((block) => block.ledger_height === upper.ledger_height - 1), 'the next Ledger block is on the rail');

  // A palette jump re-checks after the window request, so moving on meanwhile cancels it.
  let releaseWindow;
  respond = (path) => (path.includes('before_height=70051') ? new Promise((resolve) => { releaseWindow = () => resolve(plain(path)); }) : plain(path));
  app.tab = 'dashboard';
  const jump = app.openHeartbeatHeight(70_000);
  await new Promise((resolve) => setImmediate(resolve));
  app.tab = 'wallet';
  releaseWindow();
  await jump;
  assert.equal(app.tab, 'wallet', 'the late window does not pull the user back to Chain');
});

test('the palette lives in the tab bar and behaves as a combobox', () => {
  const html = content('www/node.html');
  const bar = html.slice(html.indexOf('<aside class="sidebar"'), html.indexOf('</aside>'));
  assert.match(bar, /class="palette-trigger" @click="openPalette\(\)"/);
  assert.match(html, /x-ref="paletteInput"[^>]*role="combobox"[^>]*aria-controls="palette-results"/);
  assert.match(html, /:aria-activedescendant="palette\.results\.length \? `palette-result-\$\{palette\.active\}` : null"/);
  assert.match(html, /class="palette-result" :id="`palette-result-\$\{index\}`" role="option"/);
  assert.match(html, /class="palette-status" :hidden="[^"]*"[^>]*aria-live="polite"/, 'the live region stays in the DOM');
  assert.match(html, /class="chain-gap" x-show="railGap\('heartbeat', index\)" @click="loadRailGap\('heartbeat', index\)"/);
  assert.match(html, /class="chain-gap" x-show="railGap\('ledger', index\)" @click="loadRailGap\('ledger', index\)"/);
});

test('dashboard cards report stale chains and isolated nodes', () => {
  const { app } = nodeApp();
  app.status = { network: 'iuna-mainnet-candidate', wallet_unlocked: true, heartbeat_mining_enabled: false, ledger_mining_enabled: true };
  app.peers = [];
  assert.equal(app.networkLabel(), 'Loading', 'an unloaded peer list is not isolation');
  assert.equal(app.networkTileDetail(), 'Loading peers');
  app.peersLoaded = true;
  assert.equal(app.networkLabel(), 'Isolated');
  const now = Math.floor(Date.now() / 1000);
  app.heartbeats = [{ height: 9, timestamp: now - 30 }];
  assert.equal(app.dashboardState('heartbeat'), 'good');
  app.heartbeats = [{ height: 9, timestamp: now - 3600 }];
  assert.equal(app.dashboardState('heartbeat'), 'bad');
  assert.equal(app.dashboardState('p2p'), 'warn');
  assert.equal(app.dashboardState('heartbeatMining'), 'idle');
  assert.equal(app.dashboardState('ledgerMining'), 'good');
  assert.equal(app.dashboardState('ledger'), 'idle', 'no Ledger block yet is not a healthy Ledger chain');
  assert.equal(app.dashboardState('mempool'), 'idle');
  app.status.pending_mining_tickets = 2;
  assert.equal(app.dashboardState('mempool'), 'good');
  assert.equal(app.networkTileDetail(), 'No peers connected');
  const html = content('www/node.html');
  const dashboard = html.slice(html.indexOf('<section class="dashboard"'), html.indexOf(`<section x-show="tab === 'wallet'">`));
  assert.equal((dashboard.match(/class="status-tile"/g) || []).length, 6);
  for (const label of ['Heartbeat chain', 'Ledger chain', 'Network', 'Heartbeat mining', 'Ledger mining', 'Mempool']) {
    assert.match(dashboard, new RegExp(`>${label}<`));
  }
  assert.doesNotMatch(dashboard, /wallet_balance|activityItems/, 'the dashboard shows node status only');
  app.status.heartbeat_height = 9;
  app.peers = [{ heartbeat_height: 10 }];
  assert.equal(app.syncTarget(), null, 'one block behind is normal propagation');
  app.peers = [{ heartbeat_height: 50 }, { heartbeat_height: null }];
  assert.equal(app.syncTarget(), 50);
  assert.equal(app.syncPercent(), 18);
  assert.equal(app.networkLabel(), 'Syncing 18%');
  assert.equal(app.syncLabel(), 'Syncing 18%');
  assert.equal(app.networkHeight(), 50);
  assert.equal(app.dashboardState('heartbeat'), 'warn', 'an old tip while syncing is not a stall');
  assert.match(html, /class="sync-card" x-show="syncing\(\)"/);
  assert.match(html, /<strong>Syncing…<\/strong>/);
  assert.match(html, /class="sync-card-progress"/);
  assert.doesNotMatch(html, /class="notice sync"/);
  app.status.heartbeat_height = 50;
  assert.equal(app.syncLabel(), 'Up to date');
  assert.equal(app.networkLabel(), 'Connected');
  // A side branch downloads without a height gap: the node's own branch can be as high.
  app.peers = [{ heartbeat_height: 50, syncing: true }];
  assert.equal(app.syncTarget(), null);
  assert.equal(app.networkLabel(), 'Syncing');
  assert.equal(app.syncLabel(), 'Syncing');
  assert.equal(app.dashboardState('p2p'), 'warn');
  assert.equal(app.dashboardState('heartbeat'), 'warn');
  app.peers = [{ heartbeat_height: 50, syncing: false }];
  assert.equal(app.networkLabel(), 'Connected');
  app.peers = [];
  assert.equal(app.syncLabel(), 'No peers');
  assert.equal(app.networkHeight(), null);
});

test('dashboard uses single-line ages and wallet activity grows in pages', () => {
  const { app } = nodeApp();
  const now = Math.floor(Date.now() / 1000);
  app.heartbeats = [{ height: 20, timestamp: now - 12 }];
  app.ledgerBlocks = [{ height: 19, timestamp: now - 75 }];
  assert.ok([12, 13].includes(Number(app.heartbeatAgeLabel().split(' ')[0])));
  assert.equal(app.ledgerAgeLabel(), '1 min ago');
  app.ledgerBlocks = [{ height: 19, timestamp: now - (3 * 3600 + 120) }];
  assert.equal(app.ledgerAgeLabel(), '3 h ago');

  app.activity = {
    pending: [],
    confirmed: Array.from({ length: 60 }, (_, index) => ({ id: String(index) })),
  };
  assert.equal(app.visibleActivityItems().length, 25);
  assert.equal(app.activityHasMore(), true);
  app.loadMoreActivity();
  assert.equal(app.visibleActivityItems().length, 50);
});

test('the balance sits at the top of the wallet, not in the sidebar', () => {
  const html = content('www/node.html');
  const sidebar = html.slice(html.indexOf('<aside class="sidebar"'), html.indexOf('</aside>'));
  assert.doesNotMatch(sidebar, /wallet_balance/);
  const wallet = html.slice(html.indexOf(`<section x-show="tab === 'wallet'">`), html.indexOf(`<section x-show="tab === 'mining'">`));
  const balance = wallet.indexOf('class="panel balance-panel"');
  assert.ok(balance > 0 && balance < wallet.indexOf('<h2>Send IUNA</h2>'), 'the balance comes before Send');
  assert.match(html, /\.balance-amount \{[^}]*white-space: nowrap/);
  assert.match(html, /\.status-tile-value \{[^}]*white-space: nowrap/);
});

test('wallet activity includes mining rewards and UTXOs open separately', async () => {
  const { app } = nodeApp();
  assert.equal(app.activityLabel({ kind: 'heartbeat_reward' }), 'Heartbeat reward');
  assert.equal(app.activityLabel({ kind: 'ledger_reward' }), 'Ledger reward');
  assert.equal(app.activitySign({ kind: 'heartbeat_reward' }), '+');
  assert.equal(app.activitySign({ kind: 'ledger_reward' }), '+');
  const requests = [];
  let tip = 't1';
  app.getJson = async (path) => {
    requests.push(path);
    const offset = Number(new URL(path, 'http://node').searchParams.get('offset') || 0);
    return { public_key: 'k', tip_hash: tip, total: 3, utxos: [{ transaction_id: 'aa', output_index: offset }], next_offset: offset < 2 ? offset + 1 : null };
  };
  await app.openUtxos();
  assert.equal(app.walletView, 'utxos');
  assert.equal(app.utxoPage.utxos.length, 1);
  await app.loadUtxos(true);
  assert.deepEqual([...app.utxoPage.utxos.map((utxo) => utxo.output_index)], [0, 1]);
  tip = 't2';
  await app.loadUtxos(true);
  assert.equal(requests.at(-1), '/api/wallet/utxos?limit=202', 'a new tip reloads from the first output, one page further');
  assert.equal(app.utxoPage.tip_hash, 't2');

  const html = content('www/node.html');
  assert.match(html, /@click="openUtxos\(\)">UTXOs/);
  assert.match(html, /id="utxo-title">Unspent outputs/);
  assert.match(html, /status\.wallet_utxos/);
  assert.doesNotMatch(html, /activity\?\.utxos\.length \?\? status\.utxos/);
  assert.doesNotMatch(html, /<details class="tx-card" style="margin-top:12px" x-show="activity\?\.utxos/);
});

test('wallet panel opens a filterable wallet-address tab', async () => {
  const { app } = nodeApp();
  const addresses = [
    { kind: 'mining', index: null, address: 'aa', used: true, current: false },
    { kind: 'receive', index: 0, address: 'bb', used: false, current: true },
    { kind: 'change', index: 0, address: 'cc', used: false, current: false },
  ];
  let requested;
  app.postJson = async (path) => { requested = path; return { addresses }; };
  await app.openWalletAddresses();
  assert.equal(requested, '/api/wallet/addresses');
  assert.equal(app.walletView, 'addresses');
  assert.deepEqual(app.visibleWalletAddresses().map((item) => item.address), ['aa', 'bb']);
  app.walletAddressFilter = 'all';
  assert.deepEqual(app.visibleWalletAddresses().map((item) => item.address), ['aa', 'bb', 'cc']);
  assert.equal(app.walletAddressLabel(addresses[0]), 'Mining address');
  assert.equal(app.walletAddressLabel(addresses[1]), 'Receive #1');
  assert.equal(app.shortcutsAvailable(), true, 'a tab is not a dialog');

  const html = content('www/node.html');
  assert.match(html, /@click="openWalletAddresses\(\)"[^>]*>Addresses/);
  assert.match(html, /id="wallet-addresses-title">Wallet addresses/);
  assert.match(html, /x-for="item in visibleWalletAddresses\(\)"/);
});

test('wallet activity filters each protocol action and keeps filtered infinite scroll', () => {
  const { app } = nodeApp();
  const make = (kind, count) => Array.from({ length: count }, (_, index) => ({ kind, id: `${kind}-${index}` }));
  app.activity = {
    pending: [],
    confirmed: [
      ...make('sent', 30),
      ...make('ticket', 30),
      ...make('heartbeat_reward', 30),
      ...make('ledger_reward', 30),
    ],
  };
  app.activityFilters = { transfers: false, tickets: true, heartbeatRewards: false, ledgerRewards: false };
  assert.equal(app.activityCode({ kind: 'sent' }), 'TX');
  assert.equal(app.activityCode({ kind: 'ticket' }), 'TI');
  assert.equal(app.activityCode({ kind: 'heartbeat_reward' }), 'HR');
  assert.equal(app.activityCode({ kind: 'ledger_reward' }), 'LR');
  assert.equal(app.activityLabel({ kind: 'sent' }), 'Sent');
  assert.equal(app.filteredActivityItems().length, 30);
  assert.equal(app.visibleActivityItems().length, 25);
  assert.equal(app.activityHasMore(), true);
  app.loadMoreActivity();
  assert.equal(app.visibleActivityItems().length, 30);
  assert.equal(app.activityHasMore(), false);

  const html = content('www/node.html');
  for (const label of ['Transfers', 'Tickets', 'Heartbeat rewards', 'Ledger rewards']) {
    assert.match(html, new RegExp(`>${label}<`));
  }
  for (const type of ['transfers', 'tickets', 'heartbeatRewards', 'ledgerRewards']) {
    assert.match(html, new RegExp(`activity-filter ${type}`));
  }
  assert.match(html, /:class="\[activityType\(item\), \{pending: item\.pending\}\]"/);
  assert.match(html, /class="activity-title" x-text="activityLabel\(item\)"/);
  assert.match(html, /class="utxo-details-button"/);
  assert.match(html, /x-ref="activitySentinel"/);
});

test('wallet activity infinite scroll stops re-checking when nothing can load', async () => {
  const { app } = nodeApp();
  // Alpine drains $nextTick callbacks synchronously; count how often one is queued.
  let ticks = 0;
  app.$nextTick = () => { ticks += 1; };
  app.activity = { pending: [], confirmed: [{ kind: 'ticket', id: 'only' }], next_before_height: null };
  app.activityFilters = { transfers: true, tickets: false, heartbeatRewards: false, ledgerRewards: false };
  await app.loadMoreActivity();
  assert.equal(ticks, 0, 'an exhausted filtered list must not schedule another check');

  app.activity.next_before_height = 400;
  app.activityBusy = true;
  await app.loadMoreActivity();
  assert.equal(ticks, 0, 'a page already in flight must not schedule another check');
});

function observedActivity(app) {
  const calls = [];
  const timers = [];
  app.activityObserver = {
    observe: () => calls.push('observe'),
    unobserve: () => calls.push('unobserve'),
  };
  app.$refs = { activitySentinel: {} };
  app.$nextTick = (callback) => callback();
  return { calls, timers };
}

test('wallet activity re-checks the sentinel exactly once after the list grows', async () => {
  const { app } = nodeApp();
  const { calls } = observedActivity(app);
  app.activity = {
    public_key: 'wallet',
    pending: [],
    confirmed: Array.from({ length: 60 }, (_, index) => ({ kind: 'sent', id: String(index) })),
    next_before_height: 600,
  };
  await app.loadMoreActivity();
  assert.equal(app.activityVisibleCount, 50);
  assert.deepEqual(calls, ['unobserve', 'observe']);

  calls.length = 0;
  app.activityVisibleCount = 60;
  app.getJson = async () => ({
    pending: [],
    confirmed: [{ kind: 'sent', id: 'older', heartbeat_height: 599 }],
    next_before_height: 400,
  });
  await app.loadMoreActivity();
  assert.equal(app.activityVisibleCount, 85);
  assert.deepEqual(calls, ['unobserve', 'observe']);
});

test('wallet activity pages that add nothing visible keep the count and keep loading', async () => {
  const { app } = nodeApp();
  const { calls } = observedActivity(app);
  app.activity = { public_key: 'wallet', pending: [], confirmed: [], next_before_height: 600 };
  app.activityFilters = { transfers: false, tickets: true, heartbeatRewards: false, ledgerRewards: false };
  app.getJson = async () => ({
    pending: [],
    confirmed: [{ kind: 'sent', id: 'older', heartbeat_height: 599 }],
    next_before_height: 400,
  });
  await app.loadMoreActivity();
  assert.equal(app.activityVisibleCount, 25);
  assert.equal(app.activity.next_before_height, 400);
  assert.deepEqual(calls, ['unobserve', 'observe'], 'the sentinel is still in view, so the next page loads');
});

test('a failed activity page retries later instead of stalling', async () => {
  const delays = [];
  const { app, messages } = nodeApp({ setTimeout: (callback, delay) => { delays.push(delay); callback(); return 1; } });
  const { calls } = observedActivity(app);
  app.activity = { public_key: 'wallet', pending: [], confirmed: [], next_before_height: 600 };
  app.getJson = async () => { throw new Error('node offline'); };
  await app.loadMoreActivity();
  assert.equal(messages.at(-1).message, 'node offline');
  assert.deepEqual(delays, [5000]);
  assert.deepEqual(calls, ['unobserve', 'observe']);
  assert.equal(app.activityBusy, false);
});

test('an activity page that lands after a refresh moved the cursor is dropped', async () => {
  const { app } = nodeApp();
  observedActivity(app);
  app.activity = { public_key: 'wallet', pending: [], confirmed: [], next_before_height: 600 };
  app.getJson = async () => {
    // A refresh lands first, with a newer first page.
    app.activity = { public_key: 'wallet', pending: [], confirmed: [{ kind: 'sent', id: 'new', heartbeat_height: 800 }], next_before_height: 700 };
    return { pending: [], confirmed: [{ kind: 'sent', id: 'older', heartbeat_height: 599 }], next_before_height: 400 };
  };
  await app.loadMoreActivity();
  assert.deepEqual(app.activity.confirmed.map((item) => item.id), ['new']);
  assert.equal(app.activity.next_before_height, 700);
});

test('a replaced activity observer is not revived by a late re-check', () => {
  const { app } = nodeApp();
  const { calls } = observedActivity(app);
  let later;
  app.$nextTick = (callback) => { later = callback; };
  app.recheckActivitySentinel();
  app.activityObserver = { observe: () => {}, unobserve: () => {} };
  later();
  assert.deepEqual(calls, []);
});

test('wallet activity infinite scroll fetches the next Heartbeat page', async () => {
  const { app } = nodeApp();
  app.activity = {
    public_key: 'wallet',
    pending: [],
    confirmed: Array.from({ length: 25 }, (_, index) => ({ kind: 'sent', id: `new-${index}` })),
    next_before_height: 600,
  };
  app.activityVisibleCount = 25;
  app.getJson = async (path) => {
    assert.equal(path, '/api/wallet/activity?before_height=600');
    return {
      pending: [],
      confirmed: [{ kind: 'heartbeat_reward', id: 'older', heartbeat_height: 599 }],
      next_before_height: 400,
    };
  };

  await app.loadMoreActivity();

  assert.equal(app.activity.confirmed.at(-1).id, 'older');
  assert.equal(app.activity.next_before_height, 400);
  assert.equal(app.activityPageDepth, 1);
});

test('chain overview labels miners and identifies the local wallet', () => {
  const { app } = nodeApp();
  const mine = '00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff';
  app.status = { wallet_public_key: mine };
  assert.equal(app.minerLabel(mine), 'ccddeeff (me)');
  assert.equal(app.minerLabel('ff'.repeat(32)), 'ffffffff');
  assert.equal(app.minerLabel('invalid'), '-');

  const html = content('www/node.html');
  assert.match(html, /minerLabel\(block\.miner_public_key\)/);
  assert.match(html, /minerLabel\(block\.ledger_miner_public_key \|\| block\.miner_public_key\)/);
  assert.equal(app.chainView, 'ledger');
  app.setChainView('heartbeat');
  assert.equal(app.chainView, 'heartbeat');
  app.setChainView('ledger');
  assert.equal(app.chainView, 'ledger');
  app.setChainView('invalid');
  assert.equal(app.chainView, 'ledger');
  assert.match(html, /class="panel chain-panel"/);
  assert.match(html, /class="chain-tabs" role="tablist"/);
  assert.match(html, />Heartbeat<\/button>/);
  assert.match(html, />Ledger<\/button>/);
  assert.doesNotMatch(html, /<h2>Heartbeat chain<\/h2>/);
  assert.doesNotMatch(html, /<h2>Ledger chain<\/h2>/);
  assert.match(html, /@scroll\.passive="handleChainScroll\('heartbeat', \$event\)"/);
  assert.match(html, /@scroll\.passive="handleChainScroll\('ledger', \$event\)"/);
  assert.match(html, /class="chain-block chain-block-building"/);
  assert.match(html, /class="chain-block-main"/);
  assert.match(html, /class="chain-block-meta"/);
  assert.match(html, /block\.ticket_count/);
  assert.match(html, /block\.ledger_transaction_count/);
  assert.match(html, /button\.chain-block:hover, button\.chain-block:focus-visible/);
  assert.match(html, /\.chain-block\.selected \{ border-color: var\(--accent\); background: var\(--accent-soft\);/);
  assert.match(html, /\.chain-block\.new-block \{ animation: chain-block-arrive/);
  assert.doesNotMatch(html, /class="chain-height">#/);
  const heartbeatBuilding = html.slice(
    html.indexOf('aria-label="Next Heartbeat being searched"'),
    html.indexOf('<template x-for="(block, index) in heartbeats"'),
  );
  assert.match(heartbeatBuilding, /mempool\.mining_tickets/);
  assert.doesNotMatch(heartbeatBuilding, /worker|chain-miner/i);
  const ledgerBuilding = html.slice(
    html.indexOf('aria-label="Next Ledger block being searched"'),
    html.indexOf('<template x-for="(block, index) in ledgerBlocks"'),
  );
  assert.match(ledgerBuilding, /mempool\.ledger_transactions/);
  assert.doesNotMatch(ledgerBuilding, /chain-miner/i);
});

test('chain rails append older heartbeat pages and derive older Ledger blocks', async () => {
  const { app } = nodeApp();
  app.status = { ledger_blocks: 2 };
  app.heartbeats = [{ block_hash: 'h3', height: 3, has_ledger_block: true }];
  app.syncLedgerBlocks();
  app.heartbeatPage = { limit: 2, busy: false, hasMore: true };
  app.getJson = async (path) => {
    assert.equal(path, '/api/heartbeats?limit=2&before_height=3');
    return [
      { block_hash: 'h2', height: 2, has_ledger_block: false },
      { block_hash: 'h1', height: 1, has_ledger_block: true },
    ];
  };

  await app.loadMoreHeartbeats('ledger');
  assert.equal(app.heartbeats.map((block) => block.height).join(','), '3,2,1');
  assert.equal(app.ledgerBlocks.map((block) => block.height).join(','), '3,1');
  assert.equal(app.ledgerBlocks.map((block) => block.ledger_height).join(','), '2,1');
  assert.equal(app.heartbeatPage.hasMore, true);
});

test('the chain rails keep a bounded number of Heartbeats around where the user loads', async () => {
  const { app } = nodeApp();
  const tip = 1_000_000;
  const summary = (height) => ({ height, block_hash: `h${height}`, has_ledger_block: height % 10 === 3, ledger_blocks: Math.floor((height + 7) / 10) });
  const page = (before, limit) => Array.from({ length: Math.max(0, Math.min(limit, before)) }, (_, index) => summary(before - 1 - index));
  app.getJson = async (path) => page(Number(/before_height=(\d+)/.exec(path)[1]), Number(/limit=(\d+)/.exec(path)[1]));
  app.status = { heartbeat_height: tip, ledger_blocks: summary(tip).ledger_blocks };
  app.heartbeats = page(tip + 1, 100);
  app.syncLedgerBlocks();

  for (let scroll = 0; scroll < 12; scroll += 1) await app.loadMoreHeartbeats('heartbeat');
  const heights = Array.from(app.heartbeats, (block) => Number(block.height));
  assert.equal(heights.length, 500, 'scrolling far stays at the cap');
  assert.deepEqual(heights.slice(0, 100), page(tip + 1, 100).map((block) => block.height), 'the newest page stays');
  assert.equal(heights.at(-1), tip - 1299, 'the blocks just loaded stay');
  assert.deepEqual(heights, [...heights].sort((left, right) => right - left), 'newest first');
  const gapAt = app.heartbeats.findIndex((block, index) => app.railGap('heartbeat', index) > 0);
  assert.equal(app.railGap('heartbeat', gapAt), 800, 'the dropped middle becomes a gap');
  assert.equal(app.heartbeatPage.hasMore, true);

  // At the cap a Ledger page still ends its loop once an older Ledger block shows.
  const requests = [];
  const getJson = app.getJson;
  app.getJson = (path) => { requests.push(path); return getJson(path); };
  await app.loadMoreHeartbeats('ledger');
  assert.equal(requests.length, 1);

  // Without a focus a poll drops the oldest blocks first.
  app.heartbeatPage.focus = null;
  app.heartbeats = [...page(tip + 2, 100), ...app.heartbeats.filter((block) => block.height < tip - 98)];
  app.trimHeartbeats();
  assert.equal(app.heartbeats.length, 500);
  assert.equal(app.heartbeats[0].height, tip + 1);
  assert.equal(app.heartbeats.at(-1).height, tip - 1398, 'the oldest block went');
});

test('a short Ledger rail auto-loads until horizontal scrolling is possible', async () => {
  const { app } = nodeApp();
  app.tab = 'chain';
  app.chainView = 'ledger';
  app.heartbeats = [{ block_hash: 'h2', height: 2 }];
  app.heartbeatPage = { limit: 100, busy: false, hasMore: true };
  app.$refs = { ledgerRail: { clientWidth: 1000, scrollWidth: 950 } };
  let loads = 0;
  app.loadMoreHeartbeats = async (chain) => {
    assert.equal(chain, 'ledger');
    loads += 1;
    app.heartbeats.push({ block_hash: 'h1', height: 1 });
    app.$refs.ledgerRail.scrollWidth = 1100;
  };

  await app.ensureChainRailScrollable('ledger');
  assert.equal(loads, 1);
  assert.equal(app.heartbeats.length, 2);
});

test('newest chain selections follow their chain while older selections stay fixed', async () => {
  const { app } = nodeApp();
  const heartbeat1 = { block_hash: 'h1', height: 1 };
  const heartbeat2 = { block_hash: 'h2', height: 2, has_ledger_block: true };
  app.heartbeats = [heartbeat2, heartbeat1];
  app.ledgerBlocks = [heartbeat2];
  app.getJson = async (path) => ({ path });

  await app.selectBlock(heartbeat2, 'heartbeat');
  assert.equal(app.selectedBlockFollowsLatest, true);
  const heartbeat3 = { block_hash: 'h3', height: 3 };
  app.heartbeats = [heartbeat3, heartbeat2, heartbeat1];
  assert.equal(app.reconcileSelectedBlock(), true);
  assert.equal(app.selectedBlock.block_hash, 'h3');

  await app.selectBlock(heartbeat1, 'heartbeat');
  assert.equal(app.selectedBlockFollowsLatest, false);
  app.heartbeats = [{ block_hash: 'h4', height: 4 }, heartbeat3, heartbeat2];
  assert.equal(app.reconcileSelectedBlock(), false);
  assert.equal(app.selectedBlock.block_hash, 'h1');

  await app.selectBlock(heartbeat2, 'ledger');
  const heartbeat5 = { block_hash: 'h5', height: 5 };
  app.heartbeats = [heartbeat5, ...app.heartbeats];
  assert.equal(app.reconcileSelectedBlock(), false);
  assert.equal(app.selectedBlock.block_hash, 'h2');
  const ledger2 = { block_hash: 'h6', height: 6, has_ledger_block: true };
  app.ledgerBlocks = [ledger2, heartbeat2];
  assert.equal(app.reconcileSelectedBlock(), true);
  assert.equal(app.selectedBlock.block_hash, 'h6');
});

test('block details show Heartbeat and Ledger reward breakdowns', () => {
  const html = content('www/node.html');
  assert.match(html, /Heartbeat reward/);
  assert.match(html, /Ledger reward/);
  assert.match(html, /rewards\.heartbeat\.total/);
  assert.match(html, /rewards\.ledger\?\.subsidy/);
  assert.match(html, /rewards\.ledger\?\.ledger_transaction_fees/);
});

test('new chain heads slide both rails back to the newest block when already at the start', () => {
  const { app } = nodeApp();
  const calls = [];
  const rail = {
    scrollWidth: 640,
    scrollLeft: 0,
    scrollTo: (options) => calls.push(options),
  };
  app.$refs = { heartbeatRail: rail };
  app.$nextTick = (callback) => callback();
  app.scheduleChainHeadSlide(
    'heartbeatRail',
    { width: 500, atStart: true },
    'old-head',
    'new-head',
  );
  assert.equal(rail.scrollLeft, 140);
  assert.equal(calls.length, 1);
  assert.equal(calls[0].left, 0);
  assert.equal(calls[0].behavior, 'smooth');

  calls.length = 0;
  app.scheduleChainHeadSlide(
    'heartbeatRail',
    { width: 500, atStart: false },
    'new-head',
    'newer-head',
  );
  assert.equal(calls.length, 0);

  const html = content('www/node.html');
  assert.match(html, /x-ref="heartbeatRail"/);
  assert.match(html, /x-ref="ledgerRail"/);
  assert.match(html, /\.chain-detail \.detail-kv \{ display: grid; grid-template-columns: 130px/);
});

test('chain mempool opens full Ledger transaction and Heartbeat ticket details', async () => {
  const { app } = nodeApp();
  app.mempool = {
    ledger_transactions: [{ id: 'tx', version: 1, total_output: 12, fee: 3, fee_split: { heartbeat_miner: { value: 1, owner: null }, ledger_winner: { value: 2, owner: null } }, inputs: [{ transaction_id: 'in', output_index: 0 }], outputs: [{ owner: 'alice', value: 12 }] }],
    mining_tickets: [{ id: 'ticket', version: 1, budget: 38, fee: 2, duration: 10, lifecycle_heartbeats: 19, mining_public_key: 'miner', inputs: [], change: { owner: 'change', value: 5 } }],
  };
  const items = app.mempoolItems();
  assert.equal(
    items.map((item) => `${item.kind}:${item.amount}`).join(','),
    'Ledger transaction:12,Mining ticket:38',
  );
  app.openTransactionModal(items[0]);
  assert.equal(app.selectedTransaction.item.id, 'tx');
  assert.equal(app.selectedTransaction.source, 'Mempool');
  assert.equal(app.transactionModalInputs().length, 1);
  assert.equal(
    app.transactionModalOutputs().map((output) => `${output.label}:${output.value}`).join(','),
    'Output 1:12,Heartbeat miner fee:1,Ledger winner fee:2',
  );
  assert.equal(app.transactionModalOutputs()[1].owner, null);
  assert.match(app.transactionModalOutputs()[1].note, /known once mined/);
  app.closeModals();
  assert.equal(app.selectedTransaction, null);
  app.openTransactionModal(items[1]);
  assert.equal(app.transactionModalOutputs().map((output) => output.label).join(','), 'Ticket budget,Change,Inclusion fee');
  assert.equal(app.transactionModalOutputs().reduce((total, output) => total + output.value, 0), 45);
  assert.match(app.transactionModalOutputs()[0].note, /in 19 slices/);
  assert.equal(app.transactionModalOutputs()[0].owner, undefined);
  assert.equal(app.transactionModalOutputs()[0].status, 'locked');
  assert.equal(app.transactionModalOutputs()[1].owner, 'change');

  await app.reconcileSelectedTransaction();
  assert.equal(app.selectedTransaction.source, 'Mempool');
  // Missing from the capped preview does not mean gone: only the node can tell.
  app.mempool = { ledger_transactions: [], mining_tickets: [] };
  app.getJson = async () => ({ id: 'ticket' });
  await app.reconcileSelectedTransaction();
  assert.equal(app.selectedTransaction.source, 'Mempool');
  app.getJson = async () => { throw Object.assign(new Error('failed'), { status: 500 }); };
  await app.reconcileSelectedTransaction();
  assert.equal(app.selectedTransaction.source, 'Mempool');
  app.getJson = async () => { throw Object.assign(new Error('gone'), { status: 404 }); };
  await app.reconcileSelectedTransaction();
  assert.equal(app.selectedTransaction.source, 'No longer in mempool');
  assert.equal(app.selectedTransaction.item.id, 'ticket');

  const html = content('www/node.html');
  const chainStart = html.indexOf(`<section x-show="tab === 'chain'">`);
  const metricsStart = html.indexOf(`<section x-show="tab === 'metrics'">`);
  const chainHtml = html.slice(chainStart, metricsStart);
  assert.match(chainHtml, /class="panel mempool-panel"/);
  assert.match(html, /class="mempool-strip"/);
  assert.match(chainHtml, /x-show="mempoolItems\(\)\.length > 0"/);
  assert.match(chainHtml, /@click="openMempoolModal\(item\)"/);
  assert.match(html, /aria-labelledby="transaction-modal-title"/);
  assert.match(html, /transactionModalInputs\(\)/);
  assert.match(html, /transactionModalOutputs\(\)/);
  assert.match(html, /class="utxo-flow"/);
});

test('Heartbeat ticket purchases reuse the transaction modal with their fee', () => {
  const { app } = nodeApp();
  app.selectedBlock = { height: 42 };
  const ticket = {
    id: 'ticket',
    version: 1,
    budget: 100,
    duration: 10,
    lifecycle_heartbeats: 19,
    fee: 3,
    mining_public_key: 'miner',
    lottery_seed: 'seed',
    inputs: [],
    change: null,
  };
  app.openHeartbeatTicketModal(ticket);
  assert.equal(app.selectedTransaction.source, 'Heartbeat 42');
  assert.equal(app.selectedTransaction.item.kind, 'Mining ticket');
  assert.equal(app.selectedTransaction.item.fee, 3);
  assert.equal(app.transactionModalOutputs()[0].value, 100);

  const html = content('www/node.html');
  assert.match(html, /@click="openHeartbeatTicketModal\(ticket\)"/);
  assert.doesNotMatch(html, /<details class="tx-card">\s*<summary><span class="pill">Ticket/);
});

test('mempool modals load full detail and report items that left', async () => {
  const { app } = nodeApp();
  const item = { id: 'tx', kind: 'Ledger transaction', amount: 12, input_count: 1, output_count: 1 };
  app.getJson = async (path) => {
    assert.equal(path, '/api/mempool/tx');
    assert.equal(app.selectedTransaction.loading, true);
    return { inputs: [{ transaction_id: 'in', output_index: 0 }], outputs: [{ owner: 'alice', value: 12 }] };
  };
  await app.openMempoolModal(item);
  assert.equal(app.selectedTransaction.loading, false);
  assert.equal(app.selectedTransaction.item.kind, 'Ledger transaction');
  assert.equal(app.transactionModalInputs().length, 1);
  assert.equal(app.transactionModalOutputs()[0].owner, 'alice');

  app.getJson = async () => { throw Object.assign(new Error('not in the mempool'), { status: 404 }); };
  await app.openMempoolModal(item);
  assert.equal(app.selectedTransaction.source, 'No longer in mempool');
  assert.equal(app.selectedTransaction.loading, false);

  // A failed lookup says nothing about the item, and a summary must not pass for a total.
  app.getJson = async () => { throw Object.assign(new Error('failed'), { status: 500 }); };
  await app.openMempoolModal({ ...item, fee: 3, fee_split: { heartbeat_miner: { value: 1 }, ledger_winner: { value: 2 } } });
  assert.equal(app.selectedTransaction.source, 'Mempool');
  assert.equal(app.selectedTransaction.detailMissing, true);
  assert.equal(app.transactionModalTotals().out, null);

  // The next poll recovers a live item, and a late answer cannot touch another modal.
  app.mempool = { ledger_transactions: [{ id: 'tx' }], mining_tickets: [] };
  app.getJson = async () => ({ inputs: [{ transaction_id: 'in', output_index: 0, value: 15 }], outputs: [{ owner: 'alice', value: 12 }] });
  await app.reconcileSelectedTransaction();
  assert.equal(app.selectedTransaction.detailMissing, false);
  assert.equal(app.transactionModalTotals().balanced, true);

  app.mempool = { ledger_transactions: [], mining_tickets: [] };
  let reject;
  app.getJson = () => new Promise((_, fail) => { reject = fail; });
  const late = app.reconcileSelectedTransaction();
  app.openBlockTransactionModal({ id: 'tx', inputs: [], outputs: [] });
  reject(Object.assign(new Error('gone'), { status: 404 }));
  await late;
  assert.match(app.selectedTransaction.source, /^Heartbeat/);

  let finish;
  app.getJson = () => new Promise((resolve) => { finish = resolve; });
  const pending = app.openMempoolModal(item);
  app.closeTransactionModal();
  finish({ inputs: [] });
  await pending;
  assert.equal(app.selectedTransaction, null);
});

test('every transaction modal balances and shows its fee as an output', async () => {
  const input = (value) => ({ transaction_id: 'in', output_index: 0, public_key: 'key', signature: 'sig', value });
  const split = (heartbeat, winner, owners = [null, null]) => ({
    heartbeat_miner: { value: heartbeat, owner: owners[0] },
    ledger_winner: { value: winner, owner: owners[1] },
  });
  const ledger = (fields) => ({
    id: 'tx',
    version: 1,
    total_output: 90,
    fee: 7,
    inputs: [input(60), input(37)],
    outputs: [{ owner: 'alice', value: 80 }, { owner: 'change', value: 10 }],
    ...fields,
  });
  const ticket = (fields) => ({
    id: 'ticket',
    version: 1,
    budget: 80,
    duration: 10,
    lifecycle_heartbeats: 19,
    fee: 7,
    mining_public_key: 'miner',
    lottery_seed: 'seed',
    inputs: [input(97)],
    change: { owner: 'change', value: 10 },
    ...fields,
  });
  const summary = ({ inputs, outputs, change, lottery_seed: _, ...rest }) => rest;
  const opened = {
    'mempool Ledger transaction': async (app) => {
      const full = ledger({ fee_split: split(3, 4) });
      app.getJson = async () => full;
      await app.openMempoolModal({ ...summary(full), kind: 'Ledger transaction', amount: 90 });
    },
    'block Ledger transaction': (app) => app.openBlockTransactionModal(ledger({ fee_split: split(3, 4, ['miner', 'winner']) })),
    'mempool Mining ticket': async (app) => {
      const full = ticket();
      app.getJson = async () => full;
      await app.openMempoolModal({ ...summary(full), kind: 'Mining ticket', amount: 80 });
    },
    'block Mining ticket': (app) => app.openHeartbeatTicketModal(ticket({ fee_recipient: 'miner' })),
  };
  for (const [name, open] of Object.entries(opened)) {
    const { app } = nodeApp();
    await open(app);
    const totals = app.transactionModalTotals();
    assert.equal(totals.in, 97, name);
    assert.equal(totals.out, 97, name);
    assert.equal(totals.balanced, true, name);
    const fees = app.transactionModalOutputs().filter((output) => output.kind === 'fee');
    assert.equal(fees.reduce((total, output) => total + output.value, 0), 7, name);
  }
});

test('mempool fees stay visible while the detail loads or fails', async () => {
  const { app } = nodeApp();
  const item = {
    id: 'tx',
    kind: 'Ledger transaction',
    fee: 3,
    fee_split: { heartbeat_miner: { value: 1, owner: null }, ledger_winner: { value: 2, owner: null } },
  };
  let seen;
  app.getJson = async () => {
    seen = app.transactionModalOutputs().map((output) => output.value).join(',');
    assert.equal(app.transactionModalTotals().in, null);
    throw new Error('not in the mempool');
  };
  await app.openMempoolModal(item);
  assert.equal(seen, '1,2');
  assert.equal(app.transactionModalOutputs().map((output) => output.value).join(','), '1,2');
  // Without inputs there is nothing to compare, which is not a zero.
  assert.equal(app.transactionModalTotals().in, null);
  assert.equal(app.transactionModalTotals().out, null);
  assert.equal(app.transactionModalTotals().balanced, false);
});

test('a locked wallet cannot submit the backup form as an unlock', async () => {
  const { app } = nodeApp();
  const posted = [];
  app.postJson = async (_, body) => { posted.push(body); return {}; };
  app.refresh = async () => {};
  app.status = { wallet_unlocked: true };
  app.selectWalletMode('backup');
  app.status = { wallet_unlocked: false };
  // A poll that has not run yet must not turn the unlock into a backup.
  app.walletNeedsCreation = () => false;
  app.walletAccess.password = 'a password';
  await app.accessWallet();
  assert.equal(posted[0].action, 'unlock');

  app.status = { wallet_unlocked: false };
  app.selectWalletMode('backup');
  app.walletAccess.recoveryPhrase = 'twenty four words';
  app.syncLoginVisibility();
  assert.equal(app.walletAccess.mode, '');
  assert.equal(app.walletAccess.recoveryPhrase, '');
  assert.match(content('www/node.html'), /:disabled="walletAccess\.busy \|\| !browserCanManage\(\)">Show recovery phrase/);
});

test('a fee share of zero is not listed as an output', () => {
  const { app } = nodeApp();
  app.openBlockTransactionModal({
    id: 'tx',
    total_output: 5,
    fee: 1,
    fee_split: { heartbeat_miner: { value: 0, owner: 'miner' }, ledger_winner: { value: 1, owner: 'winner' } },
    inputs: [{ transaction_id: 'in', output_index: 0, value: 6 }],
    outputs: [{ owner: 'alice', value: 5 }],
  });
  assert.equal(app.transactionModalOutputs().map((output) => output.label).join(','), 'Output 1,Ledger winner fee');
  assert.equal(app.transactionModalTotals().balanced, true);
});

test('release gates and wallet caching cover what the review found', () => {
  assert.doesNotMatch(content('e2e/iuna_e2e.py'), /TCP_TEST/);
  const nginx = content('nginx.conf');
  const wallet = nginx.slice(nginx.indexOf('server_name wallet.getiuna.org'));
  assert.match(wallet, /add_header Cache-Control "no-cache" always;/);
  const hosted = nginx.slice(nginx.indexOf('location /wallet/'), nginx.indexOf('location = /node.html'));
  assert.match(hosted, /add_header Cache-Control "no-cache" always;/);
});

test('sidebar labels stay available to assistive technology in the icon rail', () => {
  const html = content('www/node.html');
  assert.match(html, /class="nav-label">Settings</);
  assert.match(html, /\.nav-label \{ position: absolute; width: 1px; height: 1px; overflow: hidden; clip: rect\(0 0 0 0\);/);
  assert.doesNotMatch(html, /\.nav-label \{[^}]*display: none/);
});

test('elements toggled by x-show keep their layout in a class', () => {
  // Alpine removes an inline `display` when it shows an element, which silently drops grid gaps.
  const tags = content('www/node.html').match(/<[a-z][a-z0-9]*\b(?:"[^"]*"|'[^']*'|[^>"'])*>/g);
  const fragile = tags.filter((tag) => /\sx-show=/.test(tag) && /style="[^"]*display\s*:/.test(tag));
  assert.deepEqual(fragile, []);
  assert.match(content('www/node.html'), /\.stacked-form \{ display: grid; gap: 10px; \}/);
});

test('block details leave Ledger presence to the Ledger section', () => {
  const html = content('www/node.html');
  assert.doesNotMatch(html, /'Included' : 'None'/);
  assert.match(html, /No Ledger block is attached to this Heartbeat\./);
});

test('block transaction modals name the loaded Heartbeat, not the followed head', () => {
  const { app } = nodeApp();
  app.selectedBlock = { height: 43 };
  app.selectedBlockDetail = { height: 42 };
  app.openHeartbeatTicketModal({ id: 'ticket', budget: 19, lifecycle_heartbeats: 19, inputs: [], change: null });
  assert.equal(app.selectedTransaction.source, 'Heartbeat 42');

  app.openBlockTransactionModal({
    id: 'tx',
    total_output: 12,
    fee: 3,
    fee_split: { heartbeat_miner: { value: 1, owner: 'miner' }, ledger_winner: { value: 2, owner: 'winner' } },
    inputs: [],
    outputs: [{ owner: 'alice', value: 12 }],
  });
  const feeOutputs = app.transactionModalOutputs().slice(1);
  assert.equal(feeOutputs.map((output) => `${output.owner}:${output.value}`).join(','), 'miner:1,winner:2');
  assert.ok(feeOutputs.every((output) => !output.note));
  assert.equal(app.selectedTransaction.source, 'Heartbeat 42');
  assert.equal(app.selectedTransaction.item.kind, 'Ledger transaction');
  assert.equal(app.selectedTransaction.item.amount, 12);
  app.reconcileSelectedTransaction();
  assert.equal(app.selectedTransaction.source, 'Heartbeat 42');

  const html = content('www/node.html');
  assert.match(html, /@click="openBlockTransactionModal\(transaction\)"/);
  assert.doesNotMatch(html, /<details class="tx-card">\s*<summary><span class="pill">Transaction/);
});

test('transaction modal keeps keyboard focus inside and returns it on close', () => {
  const trigger = { focused: 0, focus() { this.focused += 1; } };
  const first = { focus() { document.activeElement = first; } };
  const last = { focus() { document.activeElement = last; } };
  const document = { activeElement: trigger };
  const { app } = nodeApp({ document });
  app.$nextTick = (callback) => callback();
  app.$refs = {
    transactionModal: { focus() {}, querySelectorAll: () => [first, last] },
  };
  app.openTransactionModal({ id: 'tx', kind: 'Ledger transaction', inputs: [], outputs: [] });

  let prevented = 0;
  document.activeElement = last;
  app.trapTransactionModalFocus({ shiftKey: false, preventDefault() { prevented += 1; } });
  assert.equal(document.activeElement, first);
  app.trapTransactionModalFocus({ shiftKey: true, preventDefault() { prevented += 1; } });
  assert.equal(document.activeElement, last);
  assert.equal(prevented, 2);

  app.closeTransactionModal();
  assert.equal(trigger.focused, 1);
  assert.equal(app.selectedTransaction, null);

  const html = content('www/node.html');
  assert.match(html, /@keydown\.tab="trapTransactionModalFocus\(\$event\)"/);
  // Bindings read a cleared selection on close, so the overlay must not fade out.
  assert.match(html, /x-show="selectedTransaction" x-transition:enter\.opacity /);
});

test('contacts are validated, de-duplicated and kept in browser storage', () => {
  const { app, values } = nodeApp();
  app.addContact('Alice', 'CD'.repeat(32));
  app.addContact('Alice twice', 'cd'.repeat(32));
  app.addContact('Bob', 'short');
  assert.equal(app.contacts.map((contact) => contact.name).join(','), 'Alice');
  assert.equal(JSON.parse(values.get('iunaContacts'))[0].address, 'cd'.repeat(32));
  assert.equal(app.contactName('cd'.repeat(32)), 'Alice');
});

test('activity rows open the shared transaction modal with loaded details', async () => {
  const { app } = nodeApp();
  const requests = [];
  const ticket = { id: 'ti', version: 1, budget: 38, lifecycle_heartbeats: 19, duration: 10, inputs: [], change: null, fee: 1 };
  const transaction = { id: 'tx', version: 1, inputs: [{}], outputs: [{ owner: 'a', value: 12 }], total_output: 12, fee: 3, fee_split: null };
  app.getJson = async (url) => {
    requests.push(url);
    if (url.startsWith('/api/heartbeats')) return [{ height: 7, block_hash: 'hash' }];
    if (url === '/api/blocks/hash') return { tickets: [ticket], ledger: { transactions: [transaction] } };
    if (url === '/api/mempool/pending') return { ...transaction, id: 'pending' };
    throw new Error(`unexpected ${url}`);
  };

  await app.openActivityModal({ kind: 'sent', id: 'tx', heartbeat_height: 7, amount: 5 });
  assert.equal(requests[0], '/api/heartbeats?limit=1&before_height=8');
  assert.equal(app.selectedTransaction.source, 'Heartbeat 7');
  assert.equal(app.selectedTransaction.item.kind, 'Ledger transaction');
  assert.equal(app.selectedTransaction.item.amount, 12);
  assert.equal(app.transactionModalInputs().length, 1);

  await app.openActivityModal({ kind: 'ticket', id: 'ti', heartbeat_height: 7, amount: 38 });
  assert.equal(app.selectedTransaction.item.kind, 'Mining ticket');
  assert.equal(app.transactionModalOutputs()[0].label, 'Ticket budget');

  await app.openActivityModal({ kind: 'received', id: 'pending', pending: true, amount: 5 });
  assert.equal(app.selectedTransaction.source, 'Mempool');
  assert.equal(app.selectedTransaction.item.amount, 12);

  await app.openActivityModal({ kind: 'ticket', id: 'gone', heartbeat_height: 7, amount: 38 });
  assert.equal(app.selectedTransaction.detailMissing, true);
  assert.equal(app.transactionModalOutputs().length, 0);

  requests.length = 0;
  await app.openActivityModal({ kind: 'ledger_reward', id: 'hash', heartbeat_height: 7, amount: 9 });
  assert.equal(requests.join(','), '/api/rewards/hash');
  assert.equal(app.selectedTransaction.source, 'Heartbeat 7');
  assert.equal(app.selectedTransaction.item.kind, 'Ledger reward');
  assert.equal(app.selectedTransaction.detailMissing, true);
  assert.equal(app.transactionModalOutputs().length, 0);

  const html = content('www/node.html');
  assert.match(html, /class="activity-card"[^>]*@click="openActivityModal\(item\)"/);
  assert.match(html, /\.activity-card \{[^}]*cursor: pointer/);
  assert.match(html, /@click\.stop="copyValue\(item\.id/);
});

test('clicking an activity public key opens the contact editor', () => {
  const { app, values } = nodeApp();
  const address = 'ab'.repeat(32);
  app.openContactEditor(address.toUpperCase());
  assert.equal(app.contactModalOpen, true);
  assert.equal(app.contactEditingAddress, null);
  assert.equal(app.contactForm.address, address);
  app.contactForm.name = 'Alice';
  app.saveContactEditor();
  assert.equal(app.contactModalOpen, false);
  assert.equal(JSON.parse(values.get('iunaContacts'))[0].name, 'Alice');

  app.openContactEditor(address);
  assert.equal(app.contactEditingAddress, address);
  assert.equal(app.contactForm.name, 'Alice');
  app.contactForm.name = 'Alice Updated';
  app.saveContactEditor();
  assert.equal(app.contactName(address), 'Alice Updated');

  const html = content('www/node.html');
  assert.match(html, /@click\.stop="openContactEditor\(item\.counterparty\)"/);
  assert.match(html, /id="contact-editor-title"/);
});

test('browser wallet talks to its own origin when hosted and to the local node otherwise', async () => {
  const core = await import(`data:text/javascript;base64,${Buffer.from(content('wallet/wallet-core.js')).toString('base64')}`);
  assert.equal(core.defaultApiEndpoint({ hostname: 'wallet.getiuna.org', origin: 'https://wallet.getiuna.org' }), 'https://wallet.getiuna.org');
  assert.equal(core.defaultApiEndpoint({ hostname: '127.0.0.1', origin: 'http://127.0.0.1:8080' }), 'http://127.0.0.1:18662');
  assert.equal(core.defaultApiEndpoint({ hostname: 'localhost', origin: 'http://localhost:18200' }), 'http://127.0.0.1:18662');
});

test('block rewards open the shared transaction modal with fees as inputs', async () => {
  const { app } = nodeApp();
  const requests = [];
  const breakdown = {
    block_hash: 'hash',
    height: 7,
    heartbeat: {
      total: 9,
      owner: 'miner-address',
      inputs: [
        { source: 'ledger_fee_share', id: 'x1', value: 2 },
        { source: 'inclusion_fee', id: 'ta', value: 2 },
        { source: 'expenditure', id: null, value: 5 },
      ],
      outputs: [{ source: 'heartbeat_payout', transaction_id: 'p1', output_index: 0, owner: 'miner-address', value: 9 }],
    },
    ledger: {
      total: 55,
      owner: 'finalizer-address',
      inputs: [{ source: 'subsidy', id: null, value: 50 }, { source: 'ledger_fee_share', id: 'x1', value: 5 }],
      outputs: [
        { source: 'subsidy', transaction_id: 's1', output_index: 0, owner: 'finalizer-address', value: 50 },
        { source: 'ledger_fee_share', transaction_id: 's1', output_index: 1, owner: 'finalizer-address', value: 5 },
      ],
    },
  };
  app.getJson = async (url) => {
    requests.push(url);
    if (url === '/api/rewards/hash') return breakdown;
    throw new Error(`unexpected ${url}`);
  };
  // A newer head can already be selected while the loaded detail still shows block 7.
  app.selectedBlock = { height: 8, block_hash: 'newer' };
  app.selectedBlockDetail = { block_hash: 'hash', height: 7, rewards: { heartbeat: { total: 9 }, ledger: { total: 55 } } };

  await app.openBlockRewardModal('heartbeat');
  assert.equal(requests.join(','), '/api/rewards/hash');
  assert.equal(app.selectedTransaction.source, 'Heartbeat 7');
  assert.equal(app.selectedTransaction.item.kind, 'Heartbeat reward');
  assert.equal(
    app.transactionModalInputs().map((input) => `${input.label}:${input.ref ?? '-'}:${input.value}`).join(','),
    'Ledger fee share:x1:2,Inclusion fee:ta:2,Ticket expenditure:-:5',
  );
  // Only a block-wide amount needs a note; an itemised input names its transaction.
  assert.equal(app.transactionModalInputs()[0].note, '');
  assert.match(app.transactionModalInputs()[2].note, /active mining tickets/);
  assert.equal(
    app.transactionModalOutputs().map((output) => `${output.label}:${output.ref}:${output.owner}:${output.value}`).join(','),
    'Heartbeat reward:p1:0:miner-address:9',
  );
  assert.equal(JSON.stringify(app.transactionModalTotals()), '{"in":9,"out":9,"balanced":true}');

  await app.openBlockRewardModal('ledger');
  assert.equal(
    app.transactionModalInputs().map((input) => `${input.label}:${input.ref ?? '-'}:${input.value}`).join(','),
    'Subsidy:-:50,Ledger fee share:x1:5',
  );
  // The subsidy and the fee share are two outputs of one settlement, as consensus credits them.
  assert.equal(
    app.transactionModalOutputs().map((output) => `${output.label}:${output.ref}:${output.owner}:${output.value}`).join(','),
    'Subsidy:s1:0:finalizer-address:50,Ledger fee share:s1:1:finalizer-address:5',
  );
  assert.equal(JSON.stringify(app.transactionModalTotals()), '{"in":55,"out":55,"balanced":true}');

  // A node from before reward outpoints still shows its reward as one output.
  delete breakdown.ledger.outputs;
  await app.openBlockRewardModal('ledger');
  assert.equal(
    app.transactionModalOutputs().map((output) => `${output.label}:${output.ref}:${output.owner}:${output.value}`).join(','),
    'Ledger reward::finalizer-address:55',
  );

  // A reward of zero collects nothing: its total in is zero, not unavailable.
  breakdown.heartbeat = { total: 0, owner: 'miner-address', inputs: [], outputs: [] };
  await app.openBlockRewardModal('heartbeat');
  assert.equal(JSON.stringify(app.transactionModalTotals()), '{"in":0,"out":0,"balanced":true}');

  breakdown.ledger = null;
  await app.openBlockRewardModal('ledger');
  assert.equal(app.selectedTransaction.detailMissing, true);

  // Miner and Finalizer show the paid address, which contacts store, not the public key.
  app.status = { wallet_public_key: 'aa'.repeat(32) };
  app.contacts = [{ name: 'Alice', address: 'cc'.repeat(32) }];
  assert.equal(app.blockPartyLabel('bb'.repeat(32), 'dd'.repeat(32)), 'dd'.repeat(32));
  assert.equal(app.blockPartyLabel('bb'.repeat(32), 'cc'.repeat(32)), `Alice · ${'cc'.repeat(32)}`);
  assert.equal(app.blockPartyLabel('aa'.repeat(32), 'ee'.repeat(32)), `Me · ${'ee'.repeat(32)}`);
  assert.equal(app.blockPartyLabel('aa'.repeat(32), null), '-');

  const html = content('www/node.html');
  assert.match(html, /@click="openBlockRewardModal\('heartbeat'\)"/);
  assert.match(html, /@click="openBlockRewardModal\('ledger'\)"/);
  assert.match(html, /<div class="key">Finalizer<\/div>/);
  assert.match(html, /@click="openContactEditor\(selectedBlock\?\.miner_address\)"/);
  assert.match(html, /@click="openContactEditor\(selectedBlock\?\.ledger_miner_address\)"/);
});

test('opening Chain selects the newest Ledger block once, and closing keeps it closed', async () => {
  const { app, setTab } = nodeApp();
  app.$nextTick = () => {};
  app.getJson = async () => ({});
  app.ledgerBlocks = [];
  app.heartbeats = [];
  setTab('chain');
  assert.equal(app.selectedBlock, null, 'nothing to select before a Ledger block exists');
  const newest = { block_hash: 'bb', height: 20, has_ledger_block: true };
  app.ledgerBlocks = [newest, { block_hash: 'aa', height: 10, has_ledger_block: true }];
  app.selectDefaultChainBlock();
  assert.equal(app.selectedBlock, newest);
  assert.equal(app.selectedBlockChain, 'ledger');
  assert.equal(app.selectedBlockFollowsLatest, true);

  app.clearSelectedBlock();
  app.selectDefaultChainBlock();
  assert.equal(app.selectedBlock, null, 'a closed selection stays closed while Chain is open');
  setTab('dashboard');
  setTab('chain');
  assert.equal(app.selectedBlock, newest, 'reopening Chain selects the newest Ledger block again');
});

test('one malformed refresh response leaves the other lists current', async () => {
  const errors = [];
  const responses = {
    '/api/status': { network: 'iuna-mainnet-candidate', heartbeat_height: 12 },
    '/api/heartbeats?limit=100': '',
    '/api/peers': [{ address: 'peer.example:9444', heartbeat_height: 12 }],
    '/api/mempool': { ledger_transactions: [], mining_tickets: [] },
    '/api/peer-targets': [{ address: 'peer.example:9444', connected: true }],
  };
  const { app, messages } = nodeApp({
    fetch: async (path) => {
      const body = responses[path];
      return { ok: true, status: 200, text: async () => (typeof body === 'string' ? body : JSON.stringify(body)) };
    },
    console: { error: (...args) => errors.push(args) },
  });
  app.heartbeats = [{ height: 11, block_hash: 'aa' }];
  await app.refresh();
  assert.equal(app.status.heartbeat_height, 12);
  assert.equal(app.peers.length, 1);
  assert.equal(app.peerTargets.length, 1);
  assert.equal(app.networkLabel(), 'Connected');
  assert.equal(app.heartbeats[0].block_hash, 'aa', 'a bad page keeps the loaded Heartbeats');
  assert.equal(app.pollFailures, 0, 'a bad secondary list does not slow the status poll');
  assert.match(messages.at(-1).message, /\/api\/heartbeats\?limit=100 returned an unexpected response/);
  assert.ok(errors.some(([label, detail]) => label === 'unexpected response' && detail.path.startsWith('/api/heartbeats')));
});

test('a failing peer list reads as unavailable, not as loading or isolation', async () => {
  const { app } = nodeApp({
    fetch: async (path) => (path === '/api/peers'
      ? { ok: false, status: 500, text: async () => 'peer registry unavailable' }
      : { ok: true, status: 200, text: async () => JSON.stringify(path === '/api/status' ? { network: 'iuna-mainnet-candidate' } : path === '/api/mempool' ? { ledger_transactions: [], mining_tickets: [] } : []) }),
    console: { error: () => {} },
  });
  await app.refresh(true);
  assert.equal(app.networkLabel(), 'Unavailable');
  assert.equal(app.dashboardState('p2p'), 'warn');
});

test('setup waits for a status that names the node instead of opening over a slow start', async () => {
  let statusUp = false;
  const instance = 'ab'.repeat(16);
  const { app, values } = nodeApp({
    fetch: async (path) => {
      if (path === '/api/status' && !statusUp) return { ok: false, status: 503, text: async () => 'starting' };
      const body = path === '/api/status'
        ? { network: 'iuna-mainnet-candidate', node_instance_id: instance, wallet_exists: true, wallet_unlocked: true }
        : path === '/api/mempool' ? { ledger_transactions: [], mining_tickets: [] } : [];
      return { ok: true, status: 200, text: async () => JSON.stringify(body) };
    },
    console: { error: () => {} },
  });
  values.set(`iunaSetupComplete:${instance}`, 'true');
  app.startupDismissed = false;
  app.initialized = true;
  await app.refresh(true);
  assert.equal(app.setupReady, false, 'no status yet: neither setup nor login decides');
  assert.equal(app.shortcutsAvailable(), false, 'shortcuts stay behind the waiting screen');
  app.startupDismissed = true;
  assert.equal(app.startupWaiting(), false);
  app.startupDismissed = false;
  assert.equal(app.showSetup, false);
  statusUp = true;
  await app.refresh(true);
  assert.equal(app.setupReady, true);
  assert.equal(app.showSetup, false, 'a node that finished setup before does not reopen it');
  const html = content('www/node.html');
  assert.match(html, /class="setup-overlay login-overlay" x-show="startupWaiting\(\)"/);
  assert.match(html, /<div class="shell" :inert="startupWaiting\(\)">/);
  assert.match(html, /@click="startupDismissed = true">Continue without the node/);
  assert.match(html, /Waiting for your node/);
});

test('a node that never answers fails the refresh instead of holding the startup screen', async () => {
  const { app, messages } = nodeApp({
    AbortController,
    setTimeout: (callback) => { queueMicrotask(callback); return 1; },
    fetch: (_path, { signal }) => new Promise((_resolve, reject) => {
      signal.addEventListener('abort', () => reject(Object.assign(new Error('aborted'), { name: 'AbortError' })));
    }),
    console: { error: () => {} },
  });
  app.startupDismissed = false;
  await app.refresh();
  assert.equal(app.pollFailures, 1);
  assert.match(messages.at(-1).message, /\/api\/status did not answer within 20 seconds/);
  const init = content('www/assets/iuna-ui.js').match(/async init\(\) \{[\s\S]*?\n    \},/)[0];
  assert.ok(init.indexOf('this.schedulePoll();') < init.indexOf('await this.quoteTicket(true);'),
    'a hanging ticket quote does not delay polling or the startup screen buttons');
});

test('a refresh asked for mid-flight runs once afterwards instead of alongside', async () => {
  let active = 0;
  let overlapped = false;
  let statusCalls = 0;
  const { app } = nodeApp({
    fetch: async (path) => {
      active += 1;
      if (active > 5) overlapped = true;
      if (path === '/api/status') statusCalls += 1;
      await new Promise((resolve) => setImmediate(resolve));
      active -= 1;
      const body = path === '/api/status' ? { network: 'iuna-mainnet-candidate' } : path === '/api/mempool' ? { ledger_transactions: [], mining_tickets: [] } : [];
      return { ok: true, status: 200, text: async () => JSON.stringify(body) };
    },
  });
  const first = app.refresh(true);
  const second = app.refresh(true);
  const third = app.refresh(true);
  assert.equal(second, third, 'requests during one refresh share the follow-up');
  await Promise.all([first, second, third]);
  assert.equal(overlapped, false);
  assert.equal(statusCalls, 2);
});

test('the network menu restarts the desktop node and explains the flag elsewhere', async () => {
  const html = content('www/node.html');
  const topbar = html.slice(html.indexOf('<header class="topbar">'), html.indexOf('</header>'));
  assert.match(topbar, /<select [^>]*@change="switchNetwork\(\$event\.target\)"/);
  assert.match(topbar, /<option value="iuna-mainnet">iuna-mainnet<\/option>\s*<option value="iuna-testnet">iuna-testnet<\/option>/);
  assert.match(topbar, /:class="\{testnet: networkName\(\) === 'iuna-testnet'\}"/);

  const browser = nodeApp();
  browser.app.status = { network: 'iuna-mainnet-candidate', network_name: 'iuna-mainnet' };
  const select = { value: 'iuna-testnet' };
  await browser.app.switchNetwork(select);
  assert.equal(select.value, 'iuna-mainnet', 'a node without the desktop app keeps its network');
  assert.match(browser.messages.at(-1).message, /Start it with --network testnet to use iuna-testnet/);
  assert.equal(browser.app.networkSwitching, null);

  const calls = [];
  const window = {
    location: { hash: '', pathname: '/', search: '' },
    __TAURI__: { core: { invoke: async (command, args) => { calls.push([command, args]); } } },
  };
  vm.runInNewContext(content('www/assets/iuna-ui.js'), { window, clearTimeout: () => {}, setTimeout: () => 1 });
  const desktop = window.iunaApp();
  desktop.status = { network: 'iuna-mainnet-candidate', network_name: 'iuna-mainnet' };
  await desktop.switchNetwork({ value: 'iuna-mainnet' });
  assert.deepEqual(calls, [], 'choosing the current network does nothing');
  await desktop.switchNetwork({ value: 'iuna-testnet' });
  assert.deepEqual(JSON.parse(JSON.stringify(calls)), [['switch_desktop_network', { network: 'testnet' }]]);
  assert.equal(desktop.networkSwitching, 'iuna-testnet');

  const shared = JSON.parse(content('src-tauri/capabilities/default.json'));
  assert.ok(shared.permissions.includes('allow-switch-desktop-network'));
  assert.match(content('src-tauri/build.rs'), /"switch_desktop_network"/);
});
