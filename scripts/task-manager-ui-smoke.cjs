'use strict';

const { chromium } = require('playwright');
const fs = require('node:fs/promises');
const path = require('node:path');
const { createHash } = require('node:crypto');
const assert = require('node:assert/strict');

const root = path.resolve(__dirname, '..');

(async () => {
  const browser = await chromium.launch({ headless: true, channel: 'chrome' });
  const errors = [];
  const cspErrors = [];

  try {
    const security = JSON.parse(await fs.readFile(path.join(root, 'src-tauri/tauri.conf.json'), 'utf8')).app.security;
    const index = await fs.readFile(path.join(root, 'dist/index.html'), 'utf8');
    let productionCsp = security.csp;
    const disabled = security.dangerousDisableAssetCspModification;
    assert(!/<script\b(?![^>]*\bsrc=)/i.test(index), 'production HTML uses only external scripts');
    if (disabled !== true && !(Array.isArray(disabled) && disabled.includes('style-src'))) {
      const inlineStyle = index.match(/<style[^>]*>([\s\S]*?)<\/style>/i)?.[1] || '';
      const hash = `'sha256-${createHash('sha256').update(inlineStyle).digest('base64')}'`;
      productionCsp = productionCsp.replace(/(^|;)\s*style-src\s+([^;]+)/, (_, prefix, sources) => `${prefix} style-src ${sources} ${hash}`);
    }

    const origin = 'https://lion-tasks.test';
    const setupRoutes = async page => {
      await page.route(`${origin}/**`, async route => {
        const pathname = decodeURIComponent(new URL(route.request().url()).pathname);
        const filename = path.resolve(root, 'dist', `.${pathname === '/' ? '/index.html' : pathname}`);
        assert.ok(filename.startsWith(`${path.join(root, 'dist')}${path.sep}`));
        try {
          const body = await fs.readFile(filename);
          await route.fulfill({
            status: 200,
            contentType: filename.endsWith('.js') ? 'text/javascript' : filename.endsWith('.css') ? 'text/css' : 'text/html',
            headers: { 'Content-Security-Policy': productionCsp },
            body,
          });
        } catch (error) {
          if (error.code !== 'ENOENT') throw error;
          await route.fulfill({ status: 404, body: 'Not found' });
        }
      });
    };

    const installMock = async (page, initialLang = 'zh') => {
      await page.addInitScript(langCode => {
        const calls = { sample: 0, prepareStop: [], stop: [], detachedOpen: [], detachedSaved: [] };
        window.__tmCalls = calls;
        const profile = {
          id: 'srv-1',
          name: 'Lion200',
          host: '222.195.7.200',
          port: 22,
          username: 'dzj',
          authType: 'key',
          keyPath: '/fixture/key',
          autoReconnect: false,
          gpu: { enabled: false, intervalSec: 5, idleUtil: 5, idleMemoryMiB: 512, stableSamples: 2 },
          tunnels: [],
        };
        const state = {
          profileId: 'srv-1',
          status: 'connected',
          gpu: { status: 'unknown', availability: 'unavailable', cards: [], idleCount: 0, total: 0, intervalSec: 5 },
          slurm: { availability: 'unavailable', status: 'unknown', scope: 'mine', jobs: [], intervalSec: 30 },
          storage: { status: 'unknown', homePath: '', homeBytes: null, tmpBytes: null, totalBytes: null, intervalSec: 300 },
          tunnels: [],
          events: [],
        };
        const snapshots = {};
        let revSeq = 0;

        const makeSnapshot = count => ({
          sampledAt: Date.now(),
          sampleCount: count,
          currentUid: 1006,
          currentUser: 'dzj',
          hidePid: false,
          collectorMode: 'python3',
          perProcessNetAvailable: true,
          summary: {
            cpuPercent: 24.5,
            memoryPercent: 18.2,
            memoryUsedBytes: 90 * 1024 ** 3,
            memoryTotalBytes: 500 * 1024 ** 3,
            diskPercent: 12.0,
            netPercent: 4.5,
            netBytesPerSec: 5_600_000,
            processCount: 4,
          },
          processes: [
            {
              pid: 500, ppid: 1, uid: 1006, username: 'dzj', name: 'sshd', command: '/usr/sbin/sshd',
              state: 'S', threads: 1, startTicks: '101', isOwn: true, protected: true, canStop: false,
              cpuPercent: 0.2, memoryBytes: 12 * 1024 ** 2, diskBytesPerSec: 0, netBytesPerSec: 12000,
            },
            {
              pid: 601, ppid: 500, uid: 1006, username: 'dzj', name: 'train_worker', command: 'python3 train.py --ep 10',
              state: 'R', threads: 8, startTicks: '202', isOwn: true, protected: false, canStop: true,
              cpuPercent: 12.5, memoryBytes: 4096 * 1024 ** 2, diskBytesPerSec: 12 * 1024 ** 2, netBytesPerSec: 2_500_000,
            },
            {
              pid: 702, ppid: 1, uid: 1010, username: 'zyan', name: 'other_job', command: 'python3 other.py',
              state: 'R', threads: 16, startTicks: '303', isOwn: false, protected: false, canStop: false,
              cpuPercent: 11.8, memoryBytes: 8192 * 1024 ** 2, diskBytesPerSec: null, netBytesPerSec: null,
            },
            {
              pid: 803, ppid: 1, uid: 0, username: 'root', name: 'systemd', command: '/sbin/init',
              state: 'S', threads: 1, startTicks: '1', isOwn: false, protected: false, canStop: false,
              cpuPercent: 0.0, memoryBytes: 16 * 1024 ** 2, diskBytesPerSec: null, netBytesPerSec: null,
            },
          ],
          performance: {
            cpu: {
              model: 'Intel(R) Xeon(R) Platinum 8368Q CPU @ 2.60GHz',
              architecture: 'x86_64',
              utilization: 24.5,
              kernelUtilization: 4.1,
              currentSpeedMhz: 2800,
              baseSpeedMhz: 2600,
              maxSpeedMhz: 3700,
              sockets: 2,
              physicalCores: 76,
              logicalCores: 32,
              virtualization: 'VT-x',
              l1Cache: '3.6 MiB + 2.4 MiB',
              l2Cache: '95 MiB',
              l3Cache: '114 MiB',
              processes: 4,
              threads: 26,
              runningThreads: 2,
              handles: 30432,
              uptimeSeconds: 599811,
              loadAvg: [31.5, 32.7, 32.8],
              history: [12, 18, 22, 24.5],
              kernelHistory: [2, 3, 3.8, 4.1],
              perCore: Array.from({ length: 32 }, (_, i) => ({
                index: i,
                utilization: (i * 7) % 100,
                history: [10, 20, (i * 7) % 100],
              })),
            },
            memory: {
              totalBytes: 500 * 1024 ** 3,
              usedBytes: 90 * 1024 ** 3,
              availableBytes: 410 * 1024 ** 3,
              cachedBytes: 200 * 1024 ** 3,
              buffersBytes: 5 * 1024 ** 3,
              committedBytes: 210 * 1024 ** 3,
              commitLimitBytes: 260 * 1024 ** 3,
              slabReclaimableBytes: 48 * 1024 ** 3,
              slabUnreclaimableBytes: 6 * 1024 ** 3,
              swapTotalBytes: 2 * 1024 ** 3,
              swapUsedBytes: 1.9 * 1024 ** 3,
              utilization: 18.2,
              history: [17, 17.5, 18, 18.2],
            },
            disks: [
              {
                name: 'nvme1n1',
                model: 'SAMSUNG MZPLL',
                mediaType: 'SSD (NVMe)',
                sizeBytes: 1600 * 1024 ** 3,
                fsTotalBytes: 1500 * 1024 ** 3,
                usedBytes: 300 * 1024 ** 3,
                availableBytes: 1120 * 1024 ** 3,
                usagePercent: 20.0,
                mountUsages: [
                  { path: '/', totalBytes: 1500 * 1024 ** 3, usedBytes: 300 * 1024 ** 3, availableBytes: 1120 * 1024 ** 3, usagePercent: 20.0 },
                ],
                mountPoints: ['/'],
                activePercent: 12.0,
                readBytesPerSec: 120 * 1024 ** 2,
                writeBytesPerSec: 45 * 1024 ** 2,
                avgResponseMs: 0.8,
                queueDepth: 2,
                activeHistory: [5, 8, 12],
                readHistory: [100 * 1024 ** 2, 110 * 1024 ** 2, 120 * 1024 ** 2],
                writeHistory: [30 * 1024 ** 2, 40 * 1024 ** 2, 45 * 1024 ** 2],
              },
            ],
            networks: [
              {
                name: 'eno10',
                state: 'up',
                speedMbps: 1000,
                isWireless: false,
                ipv4: ['222.195.7.200'],
                ipv6: ['fe80::1'],
                rxBytesPerSec: 3_600_000,
                txBytesPerSec: 2_000_000,
                rxTotalBytes: 400 * 1024 ** 3,
                txTotalBytes: 260 * 1024 ** 3,
                rxHistory: [1_000_000, 2_500_000, 3_600_000],
                txHistory: [500_000, 1_200_000, 2_000_000],
              },
            ],
          },
        });

        let language = { preference: langCode, resolved: langCode };
        window.lion = {
          initialLanguage: language,
          initialTheme: { preference: 'light', resolved: 'light' },
          getInitial: async () => ({
            profiles: [profile],
            states: [state],
            version: '1.14.0',
            theme: { preference: 'light', resolved: 'light' },
            language,
            detachedWindows: [],
          }),
          setSkin: async skin => ({ skin, background: { file: null, opacity: 100, blur: 0, revision: 0 }, revision: 1 }),
          pickBackgroundImage: async () => null,
          getStagedBackgroundImage: async () => new Uint8Array(),
          commitBackgroundImage: async () => ({ skin: 'classic', background: { file: null, opacity: 100, blur: 0, revision: 0 }, revision: 1 }),
          discardBackgroundImage: async () => {},
          clearBackgroundImage: async () => ({ skin: 'classic', background: { file: null, opacity: 100, blur: 0, revision: 0 }, revision: 1 }),
          setBackgroundOpacity: async () => ({ skin: 'classic', background: { file: null, opacity: 100, blur: 0, revision: 0 }, revision: 1 }),
          getBackgroundImage: async () => new Uint8Array(),
          onAppearance: () => () => {},
          setTheme: async preference => ({ preference, resolved: preference === 'dark' ? 'dark' : 'light' }),
          setLanguage: async preference => { language = { preference, resolved: preference === 'en' ? 'en' : 'zh' }; return language; },
          onLanguage: () => () => {},
          onState: cb => { window.__tmState = status => cb({ ...state, status }); return () => {}; },
          onHostKey: () => () => {},
          onTheme: () => () => {},
          onShutdown: () => () => {},
          onDetachedWindows: () => () => {},
          onDetachedFlush: () => () => {},
          onDetachedCloseRequest: () => () => {},
          onProfileUpdated: () => () => {},
          openDetachedWindow: async (kind, profileId, snapshot) => {
            calls.detachedOpen.push({ kind, profileId, snapshot });
            snapshots[`${kind}:${profileId}`] = { revision: ++revSeq, snapshot };
            return { kind, profileId, label: `detached-${kind}-1` };
          },
          reclaimDetachedWindow: async (kind, profileId) => snapshots[`${kind}:${profileId}`] || null,
          peekDetachedSnapshot: async (kind, profileId) => snapshots[`${kind}:${profileId}`] || null,
          commitDetachedSnapshot: async (kind, profileId, rev) => {
            const key = `${kind}:${profileId}`;
            if (snapshots[key]?.revision === rev) { delete snapshots[key]; return true; }
            return false;
          },
          saveDetachedSnapshot: async snapshot => { calls.detachedSaved.push(snapshot); },
          sampleTaskManager: async () => {
            calls.sample += 1;
            return makeSnapshot(calls.sample);
          },
          prepareTaskProcessStop: async (_id, pid, startTicks) => {
            calls.prepareStop.push({ pid, startTicks });
            return {
              pid,
              name: 'train_worker',
              username: 'dzj',
              command: 'python3 train.py --ep 10',
              token: `tok-${pid}-${calls.prepareStop.length}`,
              expiresAt: Date.now() + 60_000,
            };
          },
          stopTaskProcess: async (_id, token, mode) => {
            calls.stop.push({ token, mode });
            return { pid: 601, signalled: true };
          },
          saveProfile: async p => p,
          deleteProfile: async () => {},
          connect: async () => {},
          testConnection: async () => ({ ok: true, elapsedMs: 1, host: '127.0.0.1', port: 22, hops: 0 }),
          cancelTestConnection: async () => {},
          disconnect: async () => {},
          refreshGpu: async () => {},
          prepareGpuProcessStop: async () => { throw new Error('unused'); },
          stopGpuProcess: async () => { throw new Error('unused'); },
          refreshSlurm: async () => {},
          setSlurmScope: async () => {},
          readJobLog: async () => ({ status: 'missing', shared: false }),
          prepareJobCancel: async () => { throw new Error('unused'); },
          cancelJob: async () => { throw new Error('unused'); },
          refreshStorage: async () => {},
          refreshCodex: async () => { throw new Error('unused'); },
          installCodex: async () => { throw new Error('unused'); },
          listTerminals: async () => [],
          openTerminal: async () => { throw new Error('unused'); },
          readTerminal: async () => { throw new Error('unused'); },
          writeTerminal: async () => {},
          resizeTerminal: async () => {},
          renameTerminal: async () => { throw new Error('unused'); },
          closeTerminal: async () => {},
          prepareTmpCleanup: async () => { throw new Error('unused'); },
          cleanupTmp: async () => { throw new Error('unused'); },
          updateGpu: async () => {},
          setTunnel: async () => {},
          restartTunnel: async () => {},
          pickKey: async () => null,
          trustHost: async () => {},
        };
      }, initialLang);
    };

    const page = await browser.newPage({ viewport: { width: 1360, height: 860 } });
    page.on('pageerror', err => errors.push(err.message));
    page.on('console', msg => {
      if (msg.type() === 'error' && /Content Security Policy|style-src|script-src/i.test(msg.text())) {
        cspErrors.push(msg.text());
      }
    });
    await setupRoutes(page);
    await installMock(page);
    await page.goto(`${origin}/`, { waitUntil: 'networkidle' });

    // Open Task Manager from Tools card
    await page.locator('[data-testid="tool-tasks"]').click();
    await page.locator('[data-testid="tm-processes"]').waitFor({ state: 'visible' });
    await page.locator('[data-testid="tm-row-601"]').waitFor({ state: 'visible' });

    // Verify other user disk/net show '—', own user shows live rates
    assert.equal((await page.locator('[data-testid="tm-disk-702"]').textContent()).trim(), '—');
    assert.equal((await page.locator('[data-testid="tm-net-702"]').textContent()).trim(), '—');
    assert.match((await page.locator('[data-testid="tm-disk-601"]').textContent()).trim(), /MB\/s/);
    assert.match((await page.locator('[data-testid="tm-net-601"]').textContent()).trim(), /Mbps/);

    await page.getByTestId('tm-refresh-rate').selectOption('0');
    const pausedAt = await page.evaluate(() => window.__tmCalls.sample);
    await page.evaluate(() => window.__tmState('disconnected'));
    await page.getByTestId('tm-row-601').waitFor({ state: 'detached' });
    await page.evaluate(() => window.__tmState('connected'));
    await page.getByTestId('tm-row-601').waitFor();
    assert.equal(await page.evaluate(() => window.__tmCalls.sample), pausedAt + 1);
    assert.equal(await page.getByTestId('tm-refresh-rate').inputValue(), '0');
    await page.getByTestId('tm-refresh-rate').selectOption('2000');

    // Filter: Mine only
    await page.locator('[data-testid="tm-scope-mine"]').click();
    assert.equal(await page.locator('[data-testid="tm-row-702"]').count(), 0);
    assert.equal(await page.locator('[data-testid="tm-row-601"]').count(), 1);
    await page.locator('[data-testid="tm-scope-all"]').click();

    // Verify virtual scroll + filter/search does not leave the list blank after scrolling down
    await page.locator('.tm-table-body').evaluate(el => {
      el.scrollTop = 2000;
      el.dispatchEvent(new Event('scroll'));
    });
    await page.locator('[data-testid="tm-search"]').fill('other_job');
    await page.locator('[data-testid="tm-row-702"]').waitFor({ state: 'visible' });
    assert.equal(await page.locator('[data-testid="tm-row-702"]').count(), 1);
    await page.locator('[data-testid="tm-search"]').fill('');

    // Sort by CPU descending puts 601 (12.5%) before 702 (11.8%)
    await page.locator('[data-testid="tm-sort-cpu"]').click();
    const firstPid = await page.locator('.tm-row').first().getAttribute('data-pid');
    assert.equal(firstPid, '601');

    // Right-click OTHER user process -> "Cannot end another user's process" modal, no backend stop calls
    await page.locator('[data-testid="tm-row-702"]').click({ button: 'right' });
    await page.locator('[data-testid="tm-menu-stop"]').click();
    await page.locator('[data-testid="tm-other-user-dialog"]').waitFor({ state: 'visible' });
    await page.locator('[data-testid="tm-other-user-ok"]').click();
    await page.locator('[data-testid="tm-other-user-dialog"]').waitFor({ state: 'hidden' });
    let calls = await page.evaluate(() => window.__tmCalls);
    assert.equal(calls.prepareStop.length, 0);
    assert.equal(calls.stop.length, 0);

    // Right-click OWN process -> 3-button confirm dialog (Cancel / Terminate / Force kill)
    await page.locator('[data-testid="tm-row-601"]').click({ button: 'right' });
    await page.locator('[data-testid="tm-menu-stop"]').click();
    await page.locator('[data-testid="tm-stop-dialog"]').waitFor({ state: 'visible' });
    await page.locator('[data-testid="tm-stop-terminate"]').click();
    await page.locator('[data-testid="tm-stop-dialog"]').waitFor({ state: 'hidden' });
    calls = await page.evaluate(() => window.__tmCalls);
    assert.deepEqual(calls.prepareStop, [{ pid: 601, startTicks: '202' }]);
    assert.equal(calls.stop.length, 1);
    assert.equal(calls.stop[0].mode, 'terminate');

    // Switch to Performance tab -> verify CPU (overall + per-core), Memory, Disk, Network exist and NO GPU entry
    await page.locator('[data-testid="tm-tab-performance"]').click();
    await page.locator('[data-testid="tm-performance"]').waitFor({ state: 'visible' });
    const navText = await page.locator('.tm-perf-nav').textContent();
    assert.ok(!/GPU/i.test(navText), 'Performance tab must not contain GPU section');
    await page.locator('[data-testid="tm-cpu-cores"]').click();
    await page.locator('[data-testid="tm-cpu-cores-chart"]').waitFor({ state: 'visible' });
    await page.locator('[data-testid="tm-perf-nav-memory"]').click();
    await page.locator('[data-testid="tm-memory-chart"]').waitFor({ state: 'visible' });
    await page.locator('[data-testid="tm-perf-nav-disk-nvme1n1"]').click();
    await page.locator('[data-testid="tm-disk-active-chart"]').waitFor({ state: 'visible' });
    const diskUsageText = await page.locator('[data-testid="tm-disk-usage-summary"]').textContent();
    assert.match(diskUsageText, /300 GB \/ 1\.5 TB \(20\.0%\)/);
    await page.locator('[data-testid="tm-perf-nav-net-eno10"]').click();
    await page.locator('[data-testid="tm-net-chart"]').waitFor({ state: 'visible' });

    // Detach into standalone window
    await page.locator('[data-testid="tasks-detach"]').click();
    calls = await page.evaluate(() => window.__tmCalls);
    assert.equal(calls.detachedOpen.length, 1);
    assert.equal(calls.detachedOpen[0].kind, 'tasks');
    assert.equal(calls.detachedOpen[0].snapshot.activeTab, 'performance');

    // Detached standalone page renders directly in detached mode
    const detachedPage = await browser.newPage({ viewport: { width: 1120, height: 760 } });
    detachedPage.on('pageerror', err => errors.push(err.message));
    detachedPage.on('console', msg => {
      if (msg.type() === 'error' && /Content Security Policy|style-src|script-src/i.test(msg.text())) {
        cspErrors.push(msg.text());
      }
    });
    await setupRoutes(detachedPage);
    await installMock(detachedPage);
    await detachedPage.goto(`${origin}/?detached=tasks&profileId=srv-1`, { waitUntil: 'networkidle' });
    await detachedPage.locator('[data-testid="tasks-page"].detached-mode').waitFor({ state: 'visible' });
    await detachedPage.locator('[data-testid="tm-row-601"]').waitFor({ state: 'visible' });
    assert.equal(await detachedPage.locator('[data-testid="tasks-back"]').count(), 0);
    assert.equal(await detachedPage.locator('[data-testid="tasks-detach"]').count(), 0);

    // Verify English locale translates Disk '类型' as 'Type' (not raw Chinese)
    const enPage = await browser.newPage({ viewport: { width: 1360, height: 860 } });
    enPage.on('pageerror', err => errors.push(err.message));
    enPage.on('console', msg => {
      if (msg.type() === 'error' && /Content Security Policy|style-src|script-src/i.test(msg.text())) {
        cspErrors.push(msg.text());
      }
    });
    await setupRoutes(enPage);
    await installMock(enPage, 'en');
    await enPage.goto(`${origin}/`, { waitUntil: 'networkidle' });
    await enPage.locator('[data-testid="tool-tasks"]').click();
    await enPage.locator('[data-testid="tm-tab-performance"]').click();
    await enPage.locator('[data-testid="tm-perf-nav-disk-nvme1n1"]').click();
    const diskKvText = await enPage.locator('.tm-stats-kv').textContent();
    assert.ok(diskKvText.includes('Type') && !diskKvText.includes('类型'), `Expected translated 'Type' label, got: ${diskKvText}`);

    assert.deepEqual(errors, [], `unexpected page errors: ${errors.join('; ')}`);
    assert.deepEqual(cspErrors, [], `unexpected CSP errors: ${cspErrors.join('; ')}`);
    console.log('task-manager-ui-smoke passed');
  } finally {
    await browser.close();
  }
})().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
