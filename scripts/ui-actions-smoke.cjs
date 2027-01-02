'use strict';
// Renderer-only checks: every server operation below is an in-memory mock.
const { chromium } = require('playwright');
const fs = require('node:fs/promises');
const path = require('node:path');
const { pathToFileURL } = require('node:url');
const assert = require('node:assert/strict');
const root = path.resolve(__dirname, '..');
const output = path.join(root, 'test-output');
(async () => {
  await fs.mkdir(output, { recursive: true });
  const browser = await chromium.launch({ headless: true, channel: 'chrome', args: ['--allow-file-access-from-files'] });
  const page = await browser.newPage({ locale: 'zh-CN', viewport: { width: 1440, height: 1100 } });
  const errors = [];
  page.on('pageerror', error => errors.push(error.message));
  try {
    await page.addInitScript(() => {
      const profile = { id: 'renderer-actions', name: '作业测试服务器', host: '127.0.0.1', port: 22, username: 'tester', authType: 'key', keyPath: 'test-key', autoReconnect: true, gpu: { enabled: true, intervalSec: 5, idleUtil: 5, idleMemoryMiB: 512, stableSamples: 2 }, tunnels: [] };
      const job = (id, user) => ({ id, partition: 'gpu', name: user === 'tester' ? '我的训练' : '他人的训练', user, stateCode: 'R', stateLabel: '运行中', stateTone: 'positive', elapsed: '1:20:30', nodes: 1, nodeList: 'gpu01', reasonCode: '', reasonLabel: '', priority: id === '4101' ? 43000 : 0 });
      const state = { profileId: profile.id, status: 'connected', gpu: { status: 'ready', availability: 'available', cards: [{ index: 0, uuid: 'GPU-1', name: 'NVIDIA RTX 4090', memoryTotalMiB: 24576, memoryUsedMiB: 0, utilization: 0, computeProcesses: [], idle: true, stableCount: 2 }], idleCount: 1, total: 1, intervalSec: 5, lastUpdated: Date.now(), nextPollAt: Date.now() + 5000 }, slurm: { availability: 'available', status: 'ready', scope: 'all', jobs: [job('4101', 'tester'), job('4102', 'another')], lastUpdated: Date.now(), intervalSec: 30 }, storage: { status: 'ready', homePath: '/home/tester', homeBytes: 1024 ** 3 * 2, tmpBytes: 1024 ** 2 * 32, totalBytes: 1024 ** 3 * 2 + 1024 ** 2 * 32, intervalSec: 300, lastUpdated: Date.now() }, tunnels: [], events: [] };
      let onState = () => {};
      let onTheme = () => {};
      let onAppearance = () => {};
      let onHostKey = () => {};
      let onBackendError = () => {};
      let onUpdate = () => {};
      const update = { status: 'available', currentVersion: '1.6.0', version: '1.7.1', notes: '更新测试', publishedAt: null, error: null, downloaded: 0, total: null, lastChecked: Date.now(), nextCheckAt: Date.now() + 3600000, portable: true, configured: true };
      const hostKey = { profileId: profile.id, fingerprint: 'SHA256:startup-native-host', keyType: 'ssh-ed25519', host: profile.host, port: profile.port, changed: false };
      state.status = 'awaiting-trust';
      const calls = [];
      const clone = value => JSON.parse(JSON.stringify(value));
      const record = name => calls.push(name);
      const appearance = { skin: 'classic', revision: 0, background: { file: null, opacity: 30, blur: 45, revision: 0 } };
      const publishAppearance = () => { appearance.revision++; onAppearance(clone(appearance)); return clone(appearance); };
      let candidate = null;
      window.mock = { calls, state, hostTrust: [], expire: false, update, setUpdate: patch => { Object.assign(update, patch); onUpdate(clone(update)); }, emit: () => onState(clone(state)), requestHostKey: () => { state.status = 'awaiting-trust'; onState(clone(state)); onHostKey(clone(hostKey)); }, failBackend: () => onBackendError({ message: '本地连接服务已退出，请重新启动应用。' }) };
      const backend = {
        getInitial: async () => {
          if (Object.keys(eventMethods).some(event => !window.mock.eventRegistrations.includes(event))) {
            throw Error('Initial snapshot requested before all native listeners were installed');
          }
          const staleSnapshot = clone(state);
          staleSnapshot.storage.homeBytes = 1;
          // A live state received while initial is in flight must beat its snapshot.
          onState(clone(state));
          onHostKey(clone(hostKey));
          onUpdate(clone(update));
          const expiredState = { ...clone(state), profileId: 'expired-profile', status: 'error' };
          return { profiles: [profile], states: [staleSnapshot, expiredState], version: '1.6.0', update: { ...clone(update), status: 'idle', version: null }, theme: { preference: 'light', resolved: 'light' }, appearance: clone(appearance), pendingHostKeys: [clone(hostKey), { ...clone(hostKey), profileId: 'expired-profile' }] };
        },
        setTheme: async preference => { const theme = { preference, resolved: preference === 'dark' ? 'dark' : 'light' }; onTheme(theme); return theme; },
        setSkin: async skin => { appearance.skin = skin; return publishAppearance(); },
        onAppearance: callback => { onAppearance = callback; return () => {}; },
        pickBackgroundImage: async () => {
          record('pickBackgroundImage');
          const token = crypto.randomUUID().replaceAll('-', '');
          candidate = { token, file: `background-${token}.png` };
          return candidate;
        },
        commitBackgroundImage: async token => {
          record('commitBackgroundImage');
          if (token !== candidate?.token) throw Error('Stale candidate');
          appearance.background.file = candidate.file;
          appearance.background.revision++;
          candidate = null;
          return publishAppearance();
        },
        discardBackgroundImage: async token => {
          record('discardBackgroundImage');
          if (token === candidate?.token) candidate = null;
        },
        clearBackgroundImage: async () => {
          appearance.background.file = null;
          appearance.background.revision++;
          return publishAppearance();
        },
        setBackgroundOpacity: async opacity => {
          record('setBackgroundOpacity');
          appearance.background.opacity = opacity;
          return publishAppearance();
        },
        setBackgroundBlur: async blur => {
          record('setBackgroundBlur');
          appearance.background.blur = blur;
          return publishAppearance();
        },
        onState: callback => { onState = callback; return () => {}; }, onTheme: callback => { onTheme = callback; return () => {}; }, onHostKey: callback => { onHostKey = callback; return () => {}; }, onShutdown: () => () => {}, onBackendError: callback => { onBackendError = callback; return () => {}; },
        onUpdate: callback => { onUpdate = callback; return () => {}; },
        openUpdateDownload: async () => record('openUpdateDownload'),
        draftReview: async () => [],
        stateSnapshot: async () => ({}),
        installUpdate: async () => {
          record('installUpdate');
          window.mock.setUpdate({ status: 'downloading', downloaded: 25, total: 100, error: null });
          await new Promise((_, reject) => { window.mock.failUpdate = () => { window.mock.setUpdate({ status: 'available', error: '模拟下载失败' }); reject(Error('模拟下载失败')); }; });
        },
        trustHost: async (...args) => { window.mock.hostTrust.push(args); state.status = 'connected'; onState(clone(state)); },
        pickKey: async () => 'C:\\mock\\id_ed25519',
        refreshStorage: async () => { record('refreshStorage'); onState(clone(state)); },
        setSlurmScope: async (_id, scope) => { record('setSlurmScope'); state.slurm.scope = scope; state.slurm.jobs = scope === 'mine' ? [job('4101', 'tester')] : [job('4101', 'tester'), job('4102', 'another')]; onState(clone(state)); },
        prepareJobCancel: async (_id, jobId) => { record('prepareJobCancel'); return { jobId, owner: 'tester', token: 'job-token', expiresAt: Date.now() + (window.mock.expire ? -1000 : 60000) }; },
        cancelJob: async (_id, jobId, token) => { if (token !== 'job-token') throw Error('Invalid token'); record('cancelJob'); state.slurm.jobs = state.slurm.jobs.filter(job => job.id !== jobId); onState(clone(state)); return { jobId, cancelled: true }; },
        prepareTmpCleanup: async () => { record('prepareTmpCleanup'); return { username: 'tester', uid: 1001, root: '/tmp', fileCount: 3, bytes: 32 * 1024 ** 2, token: 'tmp-token', expiresAt: Date.now() + (window.mock.expire ? -1000 : 60000) }; },
        cleanupTmp: async (_id, token) => { if (token !== 'tmp-token') throw Error('Invalid token'); record('cleanupTmp'); state.storage.tmpBytes = 0; state.storage.totalBytes = state.storage.homeBytes; onState(clone(state)); return { deletedCount: 3, cleanupStatus: 'complete' }; },
      };
      // Exercise the production Tauri bridge without starting SSH or a native process.
      const callbacks = new Map();
      const unlisteners = new Map();
      const eventMethods = { 'lion:state': 'onState', 'lion:theme': 'onTheme', 'lion:appearance': 'onAppearance', 'lion:language': 'onLanguage', 'lion:host-key': 'onHostKey', 'lion:shutdown': 'onShutdown', 'lion:backend-error': 'onBackendError', 'lion:update': 'onUpdate', 'lion:detached-windows': 'onDetachedWindows' };
      let nextId = 1;
      window.mock.eventRegistrations = [];
      window.isTauri = true;
      window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener: (_event, id) => { unlisteners.get(id)?.(); unlisteners.delete(id); } };
      window.__TAURI_INTERNALS__ = {
        metadata: {
          currentWindow: { label: 'main' },
          currentWebview: { label: 'main', windowLabel: 'main' },
        },
        transformCallback: callback => { const id = nextId++; callbacks.set(id, callback); return id; },
        unregisterCallback: id => callbacks.delete(id),
        invoke: async (command, args) => {
          if (command === 'plugin:event|listen') {
            await new Promise(resolve => setTimeout(resolve, args.event === 'lion:host-key' ? 80 : 20));
            const id = nextId++;
            const deliver = payload => callbacks.get(args.handler)?.({ event: args.event, id, payload });
            unlisteners.set(id, backend[eventMethods[args.event]]?.(deliver) || (() => {}));
            window.mock.eventRegistrations.push(args.event);
            return id;
          }
          if (command === 'plugin:event|unlisten') return;
          if (command === 'lion_background_image') {
            record('lion_background_image');
            if (args.stagedToken ? args.stagedToken !== candidate?.token : args.revision !== appearance.background.revision) throw Error('Stale background');
            // The postMessage IPC fallback delivers a JavaScript array.
            if (window.mock.corruptNextImage) {
              window.mock.corruptNextImage = false;
              return [137, 80, 78, 71, 13, 10, 26, 10];
            }
            return Array.from(atob('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGOoXffpPwAG5gMdbeS1iAAAAABJRU5ErkJggg=='), char => char.charCodeAt(0));
          }
          if (command !== 'lion_request') throw Error(`Unexpected native command: ${command}`);
          const name = args.method === 'initial' ? 'getInitial' : args.method.replace(/-([a-z])/g, (_, char) => char.toUpperCase());
          if (!backend[name]) throw Error(`Unexpected backend method: ${args.method}`);
          return backend[name](...args.args);
        },
      };
    });
    await page.goto(pathToFileURL(path.join(root, 'dist/index.html')).href);
    await page.getByTestId('storage-card').waitFor();
    assert.equal(await page.locator('.host-modal').count(), 1, 'live and recovered host-key requests are deduplicated');
    await page.getByTestId('host-accept').click();
    await page.locator('.host-modal').waitFor({ state: 'hidden' });
    assert.deepEqual(await page.evaluate(() => window.mock.hostTrust), [['renderer-actions', true, 'SHA256:startup-native-host']]);
    for (const status of ['error', 'disconnected']) {
      await page.evaluate(() => window.mock.requestHostKey());
      await page.locator('.host-modal').waitFor({ state: 'visible' });
      await page.evaluate(status => { window.mock.state.status = status; window.mock.emit(); }, status);
      await page.locator('.host-modal').waitFor({ state: 'hidden' });
    }
    assert.equal(await page.evaluate(() => window.mock.hostTrust.length), 1, 'expired prompts disappear without sending a trust decision');
    await page.evaluate(() => { window.mock.state.status = 'connected'; window.mock.emit(); });
    await page.getByTestId('add-device').click();
    await page.getByRole('button', { name: '选择私钥文件', exact: true }).click();
    assert.equal(await page.getByPlaceholder('选择本机私钥文件').inputValue(), 'C:\\mock\\id_ed25519');
    await page.getByRole('button', { name: '关闭设置', exact: true }).click();
    assert.equal(await page.getByText('连续采样确认空闲，避免瞬时误判', { exact: true }).count(), 0);
    assert.equal(await page.locator('.gpu-progress-center path').count(), 2, 'center contains the original clock outline and hands');
    assert.equal(await page.locator('.gpu-progress-center').evaluate(element => getComputedStyle(element).backgroundColor), 'rgba(0, 0, 0, 0)');
    assert.equal(await page.getByTestId('job-cancel-4101').count(), 1);
    assert.equal(await page.getByTestId('job-cancel-4102').count(), 0, 'another user has no delete button');
    assert.equal(await page.getByTestId('storage-home').innerText(), '2 GiB');
    assert.equal(await page.getByTestId('storage-tmp').innerText(), '32 MiB');
    assert.equal(await page.getByTestId('storage-total').innerText(), '2.03 GiB');
    const calls = () => page.evaluate(() => window.mock.calls);
    assert.equal((await calls()).length, 0, 'rows do not make an automatic per-job priority RPC');
    assert.equal(await page.locator('.app-titlebar').count(), 0, 'the duplicate titlebar is removed');
    assert.equal(await page.locator('.app-shell').evaluate(element => element.getBoundingClientRect().top), 0);
    const updateButton = page.getByTestId('install-update');
    await updateButton.waitFor();
    assert.match(await updateButton.getAttribute('aria-label'), /1\.7\.1/);
    await page.screenshot({ path: path.join(output, 'desktop-update-available.png'), animations: 'disabled' });
    await updateButton.click();
    await page.waitForFunction(() => document.querySelector('[data-testid="install-update"]')?.textContent.includes('25%'));
    assert.equal(await updateButton.isDisabled(), true);
    assert.equal((await calls()).filter(call => call === 'installUpdate').length, 1);
    await page.evaluate(() => window.mock.failUpdate());
    await page.getByText('更新未完成：模拟下载失败', { exact: true }).waitFor();
    assert.equal(await updateButton.isEnabled(), true, 'a failed update remains retryable');
    await page.evaluate(() => window.mock.setUpdate({ status: 'available', manualOnly: true, error: null }));
    await updateButton.click();
    assert.equal((await calls()).filter(call => call === 'installUpdate').length, 1);
    assert.equal((await calls()).filter(call => call === 'openUpdateDownload').length, 1, 'unsupported local builds open the fixed release page');
    await page.evaluate(() => window.mock.setUpdate({ status: 'idle', version: null, error: null }));
    await updateButton.waitFor({ state: 'hidden' });
    const priority = page.getByTestId('job-priority-4101');
    assert.equal(await priority.innerText(), '43,000');
    assert.equal(await priority.getByRole('button').count(), 0, 'priority is plain text');
    assert.equal(await page.getByTestId('job-priority-4102').innerText(), '0', 'zero priority is a valid value');
    await page.getByTestId('job-cancel-4101').click();
    await page.getByTestId('job-cancel-confirmation').waitFor();
    assert((await page.getByTestId('job-cancel-confirmation').innerText()).includes('tester'));
    assert.equal((await calls()).filter(call => call === 'cancelJob').length, 0);
    await page.getByTestId('job-cancel-dismiss').click();
    assert.equal((await calls()).filter(call => call === 'cancelJob').length, 0, 'dismissal sends no scancel');
    await page.getByTestId('job-cancel-4101').click();
    await page.getByTestId('job-cancel-approve').click();
    await page.getByTestId('job-cancel-confirmation').waitFor({ state: 'hidden' });
    assert.equal((await calls()).filter(call => call === 'cancelJob').length, 1);
    assert.equal(await page.getByTestId('job-cancel-4101').count(), 0);
    await page.getByTestId('tmp-cleanup').click();
    await page.getByTestId('tmp-cleanup-confirmation').waitFor();
    const cleanupText = await page.getByTestId('tmp-cleanup-confirmation').innerText();
    for (const text of ['/tmp', 'tester', 'UID 1001', '3 项', '32 MiB', '此操作无法撤销']) assert(cleanupText.includes(text), text);
    assert.equal((await calls()).filter(call => call === 'cleanupTmp').length, 0);
    await page.getByTestId('tmp-cleanup-dismiss').click();
    assert.equal((await calls()).filter(call => call === 'cleanupTmp').length, 0, 'dismissal sends no deletion');
    await page.getByTestId('tmp-cleanup').click();
    await page.getByTestId('tmp-cleanup-approve').click();
    await page.getByTestId('tmp-cleanup-confirmation').waitFor({ state: 'hidden' });
    assert.equal((await calls()).filter(call => call === 'cleanupTmp').length, 1);
    assert.equal(await page.getByTestId('storage-tmp').innerText(), '0 B');
    await page.evaluate(() => { window.mock.expire = true; });
    await page.getByTestId('tmp-cleanup').click();
    await page.getByText('确认已过期，请取消后重新统计文件。', { exact: true }).waitFor();
    assert.equal(await page.getByTestId('tmp-cleanup-approve').isDisabled(), true);
    await page.getByTestId('tmp-cleanup-dismiss').click();
    await page.evaluate(() => { window.mock.state.storage.homeBytes = null; window.mock.state.storage.tmpBytes = null; window.mock.state.storage.totalBytes = null; window.mock.state.storage.partial = true; window.mock.emit(); });
    for (const part of ['home', 'tmp', 'total']) assert.equal(await page.getByTestId(`storage-${part}`).innerText(), '—');
    assert.equal(await page.locator('.storage-warning').count(), 1, 'real scan failures still show a warning');
    await page.evaluate(() => { Object.assign(window.mock.state.storage, { homeBytes: 266240, tmpBytes: null, totalBytes: 266240, partial: false, warnings: [] }); window.mock.emit(); });
    assert.equal(await page.getByTestId('storage-home').innerText(), '260 KiB');
    assert.equal(await page.getByTestId('storage-tmp').innerText(), '—');
    assert.equal(await page.getByTestId('storage-total').innerText(), '260 KiB');
    assert.equal(await page.locator('.storage-warning, .storage-warnings').count(), 0);
    assert.equal(await page.getByTestId('tmp-cleanup').isDisabled(), true);
    await page.evaluate(() => { window.mock.state.storage.tmpBytes = 0; window.mock.emit(); });
    assert.equal(await page.getByTestId('tmp-cleanup').isDisabled(), false);
    await page.evaluate(() => { window.mock.state.status = 'disconnected'; window.mock.emit(); });
    assert.equal(await page.getByTestId('tmp-cleanup').isDisabled(), true);
    await page.evaluate(() => { window.mock.state.status = 'connected'; window.mock.state.slurm.jobs.unshift({ id: '4101', partition: 'gpu', name: '我的训练', user: 'tester', stateCode: 'R', stateLabel: '运行中', stateTone: 'positive', elapsed: '1:20:30', nodes: 1, nodeList: 'gpu01', reasonCode: '', reasonLabel: '' }); window.mock.state.storage.homeBytes = 2 * 1024 ** 3; window.mock.state.storage.tmpBytes = 32 * 1024 ** 2; window.mock.state.storage.totalBytes = 2 * 1024 ** 3 + 32 * 1024 ** 2; window.mock.state.storage.partial = false; window.mock.emit(); });
    assert.equal(await page.getByTestId('job-priority-4101').innerText(), '—', 'unknown priority displays a dash');
    for (const [skin, theme] of ['classic', 'slate'].flatMap(skin => ['light', 'dark'].map(theme => [skin, theme]))) {
      await page.setViewportSize({ width: 1440, height: 1100 });
      await page.getByTestId('open-settings').click();
      await page.getByTestId('settings-tab-appearance').click();
      await page.getByTestId(`skin-${skin}`).click();
      await page.getByTestId(`theme-${theme}`).click();
      await page.getByTestId('settings-close').click();
      await page.waitForFunction(theme => document.documentElement.dataset.theme === theme, theme);
      assert.equal(await page.locator('html').getAttribute('data-skin'), skin);
      assert.equal(await page.locator('.tunnel-card + .tools-card').count(), 1);
      assert.deepEqual(await page.locator('.tools-card .tool-entry').evaluateAll(tiles =>
        tiles.map(tile => tile.dataset.testid)), ['tool-terminal', 'tool-files', 'tool-tasks']);
      assert.equal(await page.locator('.tool-entry-icon').first().evaluate(icon => getComputedStyle(icon).width),
        skin === 'classic' ? '48px' : '42px');
      assert.equal(await page.locator('.gpu-progress-center').evaluate(element => getComputedStyle(element).backgroundColor), 'rgba(0, 0, 0, 0)');
      await page.evaluate(() => window.scrollTo(0, 0));
      await page.screenshot({ path: path.join(output, `desktop-actions-${skin}-${theme}.png`), animations: 'disabled', fullPage: true });
      for (const width of [800, 880, 1030, 1180, 1440, 2560]) {
        await page.setViewportSize({ width, height: 1100 });
        const layout = await page.evaluate(() => {
          const workspace = getComputedStyle(document.querySelector('.workspace'));
          return {
            fits: document.documentElement.scrollWidth <= innerWidth,
            padding: [workspace.paddingLeft, workspace.paddingRight],
            headingCase: getComputedStyle(document.querySelector('.sidebar-section-title')).textTransform,
          };
        });
        assert(layout.fits, `${skin}/${theme} overflows at ${width}px`);
        assert.deepEqual(layout.padding, ['44px', '44px']);
        assert.notEqual(layout.headingCase, 'uppercase');
      }
    }
    await page.setViewportSize({ width: 900, height: 1100 });
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > window.innerWidth), false, `only the jobs table scrolls horizontally: ${JSON.stringify(await page.evaluate(() => [...document.querySelectorAll('.app-shell, .workspace, .storage-card, .storage-metrics, .slurm-card, .slurm-table-wrap, .gpu-card, .device-card')].map(e => ({ cls: e.className, left: e.getBoundingClientRect().left, right: e.getBoundingClientRect().right, width: e.getBoundingClientRect().width }))))}`);
    await page.getByTestId('open-settings').click();
    await page.getByTestId('settings-tab-appearance').click();
    await page.getByTestId('background-pick').click();
    await page.getByTestId('background-thumbnail').waitFor();
    assert.equal(await page.getByTestId('background-file').count(), 0);
    assert.equal((await calls()).filter(call => call === 'lion_background_image').length, 1);
    const range = page.getByTestId('background-opacity-range');
    await range.evaluate(element => {
      for (const value of ['35', '49', '71']) {
        element.value = value;
        element.dispatchEvent(new Event('input', { bubbles: true }));
      }
    });
    assert.equal(await page.getByTestId('background-opacity-value').inputValue(), '71');
    assert(!(await calls()).includes('setBackgroundOpacity'));
    await range.dispatchEvent('change');
    assert.equal((await calls()).filter(call => call === 'setBackgroundOpacity').length, 1);
    const blurRange = page.getByTestId('background-blur-range');
    await blurRange.evaluate(element => {
      for (const value of ['20', '65']) {
        element.value = value;
        element.dispatchEvent(new Event('input', { bubbles: true }));
      }
    });
    assert.equal(await page.getByTestId('background-blur-value').inputValue(), '65');
    assert(!(await calls()).includes('setBackgroundBlur'));
    await blurRange.dispatchEvent('change');
    assert.equal((await calls()).filter(call => call === 'setBackgroundBlur').length, 1);
    assert.equal((await calls()).filter(call => call === 'lion_background_image').length, 1, 'opacity/blur updates reuse the same Blob');
    const goodSource = await page.getByTestId('background-thumbnail').getAttribute('src');
    await page.evaluate(() => { window.mock.corruptNextImage = true; });
    await page.getByTestId('background-pick').click();
    await page.waitForFunction(() => window.mock.calls.includes('discardBackgroundImage'));
    assert.equal((await calls()).filter(call => call === 'commitBackgroundImage').length, 1, 'a failed decode must never commit');
    assert.equal(await page.getByTestId('background-thumbnail').getAttribute('src'), goodSource);
    assert.equal(await page.getByTestId('background-opacity-value').inputValue(), '71');
    assert.equal(await page.getByTestId('background-blur-value').inputValue(), '65');
    for (const skin of ['slate', 'classic']) {
      await page.getByTestId(`skin-${skin}`).click();
      await page.getByTestId('settings-close').click();
      const wrap = page.locator('.slurm-table-wrap');
      const firstCell = page.locator('.slurm-table tbody tr').first().locator('td:first-child');
      await wrap.evaluate(el => { el.scrollLeft = 0; el.dispatchEvent(new Event('scroll')); });
      assert.equal(await wrap.getAttribute('data-scroll-left'), null);
      assert.equal(await firstCell.evaluate(el => getComputedStyle(el).backgroundColor), 'rgba(0, 0, 0, 0)', 'unscrolled sticky Slurm cell blends transparently into glass');
      await wrap.evaluate(el => { el.scrollLeft = 120; el.dispatchEvent(new Event('scroll')); });
      assert.equal(await wrap.getAttribute('data-scroll-left'), 'true');
      const scrolledSticky = await firstCell.evaluate(el => {
        const css = getComputedStyle(el);
        return { bg: css.backgroundColor, blur: css.backdropFilter };
      });
      assert.notEqual(scrolledSticky.bg, 'rgba(0, 0, 0, 0)', 'scrolled sticky Slurm cell activates frosted mask');
      assert.match(scrolledSticky.blur, /blur/);
      await wrap.evaluate(el => { el.scrollLeft = 0; el.dispatchEvent(new Event('scroll')); });
      await page.getByTestId('open-settings').click();
      await page.getByTestId('settings-tab-appearance').click();
    }
    await page.getByTestId('background-clear').click();
    await page.getByTestId('background-thumbnail').waitFor({ state: 'hidden' });
    await page.getByTestId('settings-close').click();
    const opaqueCells = page.locator('.slurm-table tbody tr').first().locator('td:first-child, td:last-child');
    assert((await opaqueCells.evaluateAll(elements => elements.map(el => getComputedStyle(el).backgroundColor)))
      .every(color => /^rgb\(/.test(color)), 'clearing wallpaper restores opaque sticky Slurm cells');
    await page.evaluate(() => window.mock.failBackend());
    await page.getByTestId('startup-screen').waitFor();
    assert((await page.getByTestId('startup-screen').innerText()).includes('本地连接服务已退出，请重新启动应用。'));
    assert.deepEqual(await page.locator('.startup-mark').evaluate(mark => {
      const css = getComputedStyle(mark);
      return [css.width, css.height, css.borderRadius];
    }), ['72px', '72px', '23px']);
    assert.equal(errors.length, 0, errors.join('\n'));
    const report = { serverOperations: 'mock only', tauriBridge: true, asyncListenersBeforeInitial: true, liveStateBeatsInitialSnapshot: true, startupHostKeyRecoveredAndDeduplicated: true, staleHostKeySnapshotIgnored: true, expiredHostKeyDismissed: true, disconnectedHostKeyDismissed: true, nativeKeyPicker: true, backendFailureVisible: true, ownJobsOnly: true, priorityFromQueue: true, confirmsBeforeCancel: true, confirmsBeforeCleanup: true, expiredTokenDisabled: true, nullUsageIsUnknown: true, clockCenterRestored: true, missingPriorityIsUnknown: true, calls: await calls(), rendererErrors: errors };
    await fs.writeFile(path.join(output, 'ui-actions-smoke.json'), JSON.stringify(report, null, 2));
    console.log(JSON.stringify(report, null, 2));
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
