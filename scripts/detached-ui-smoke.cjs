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
  const attachErrorListeners = page => {
    page.on('pageerror', err => errors.push(err.message));
    page.on('console', msg => {
      if (msg.type() === 'error' && /Content Security Policy|style-src|script-src/i.test(msg.text())) {
        cspErrors.push(msg.text());
      }
    });
  };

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

    const origin = 'https://lion-detached.test';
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

    const installMock = async (page, initialDetachedSnapshot = null) => {
      await page.addInitScript(seedSnapshot => {
        const clone = v => JSON.parse(JSON.stringify(v));
        const b64 = text => btoa(String.fromCharCode(...new TextEncoder().encode(text)));
        const profiles = ['alpha', 'beta'].map(id => ({
          id,
          name: id === 'alpha' ? 'Alpha 服务器' : 'Beta 服务器',
          host: '127.0.0.1',
          port: 22,
          username: 'tester',
          authType: 'key',
          keyPath: '/fixture/key',
          autoReconnect: false,
          gpu: { enabled: false, intervalSec: 5, idleUtil: 5, idleMemoryMiB: 512, stableSamples: 2 },
          tunnels: [],
        }));
        const states = Object.fromEntries(profiles.map(p => [p.id, {
          profileId: p.id,
          status: 'connected',
          gpu: { status: 'unknown', availability: 'unavailable', cards: [], idleCount: 0, total: 0, intervalSec: 5 },
          slurm: { availability: 'unavailable', status: 'unknown', scope: 'mine', jobs: [], intervalSec: 30 },
          storage: { status: 'unknown', homePath: '', homeBytes: null, tmpBytes: null, totalBytes: null, intervalSec: 300 },
          tunnels: [],
          events: [],
        }]));
        const sessions = {
          alpha: [{ id: 'alpha-1', profileId: 'alpha', title: '终端 1', defaultTitleNumber: 1, status: 'running', exitCode: null, error: null, cols: 80, rows: 24 }],
          beta: [{ id: 'beta-1', profileId: 'beta', title: '终端 1', defaultTitleNumber: 1, status: 'running', exitCode: null, error: null, cols: 80, rows: 24 }],
        };
        const terminalBuffers = {
          'alpha-1': new TextEncoder().encode('alpha prompt$ '),
          'beta-1': new TextEncoder().encode('beta prompt$ '),
        };
        const terminalBaseOffsets = { 'alpha-1': 0, 'beta-1': 0 };
        const readHooks = {};
        let openHook = null;
        let readGatePromise = null;
        let releaseReadGate = null;
        const detachedWindows = [];
        const snapshots = {};
        let revSeq = 0;
        let delayNextReclaim = null;
        let language = { preference: 'zh', resolved: 'zh' };
        let onDetachedWindows = () => {};
        let onDetachedFlush = () => {};
        let onDetachedCloseRequest = () => {};
        let onLanguage = () => {};
        let onAppearance = () => {};
        const backgroundReads = [];
        const backgroundReplies = [];
        const backgroundGates = new Map();
        let backgroundBlobs = 0;
        const createObjectURL = URL.createObjectURL.bind(URL);
        URL.createObjectURL = blob => { backgroundBlobs++; return createObjectURL(blob); };
        let onState = () => {};
        let onProfileUpdated = () => {};
        let openSeq = 0;

        if (seedSnapshot !== null && seedSnapshot !== undefined) {
          snapshots['seed'] = { revision: ++revSeq, snapshot: clone(seedSnapshot) };
        }

        const encodeBytes = bytes => {
          let binary = '';
          for (let offset = 0; offset < bytes.length; offset += 8192) {
            binary += String.fromCharCode(...bytes.subarray(offset, offset + 8192));
          }
          return btoa(binary);
        };
        window.detachedMock = {
          calls: [],
          snapshots,
          sessions,
          detachedWindows,
          seedSnapshot,
          setTerminalText(id, text) {
            terminalBaseOffsets[id] = 0;
            terminalBuffers[id] = new TextEncoder().encode(text);
          },
          setTerminalBytes(id, bytes) {
            terminalBaseOffsets[id] = 0;
            terminalBuffers[id] = Uint8Array.from(bytes);
          },
          appendTerminalText(id, text) {
            const extra = new TextEncoder().encode(text);
            const prev = terminalBuffers[id] || new Uint8Array(0);
            const next = new Uint8Array(prev.length + extra.length);
            next.set(prev);
            next.set(extra, prev.length);
            terminalBuffers[id] = next;
          },
          appendTerminalBytes(id, bytes) {
            const extra = Uint8Array.from(bytes);
            const prev = terminalBuffers[id] || new Uint8Array(0);
            const next = new Uint8Array(prev.length + extra.length);
            next.set(prev);
            next.set(extra, prev.length);
            terminalBuffers[id] = next;
          },
          truncateTerminalBuffer(id, startCursor, text) {
            terminalBaseOffsets[id] = startCursor;
            terminalBuffers[id] = new TextEncoder().encode(text);
          },
          holdReads() {
            if (!readGatePromise) {
              readGatePromise = new Promise(resolve => {
                releaseReadGate = resolve;
              });
            }
          },
          releaseReads() {
            const release = releaseReadGate;
            readGatePromise = null;
            releaseReadGate = null;
            if (release) release();
          },
          setReadHook(id, fn) {
            readHooks[id] = fn;
          },
          setOpenHook(fn) {
            openHook = fn;
          },
          setSnapshot(kind, profileId, snap) {
            snapshots[`${kind}:${profileId}`] = { revision: ++revSeq, snapshot: clone(snap) };
          },
          setDelayReclaim(targetKey, ms) {
            delayNextReclaim = { key: targetKey, ms };
          },
          setStatus(profileId, status) {
            states[profileId].status = status;
            onState(clone(states[profileId]));
          },
          emitFlush(token) { onDetachedFlush({ token }); },
          emitCloseRequest(token) { onDetachedCloseRequest({ token }); },
          emitLanguage(next) { language = next; onLanguage(next); },
          emitAppearance(next) { onAppearance(next); },
          backgroundReads,
          backgroundReplies,
          backgroundBlobCount: () => backgroundBlobs,
          holdBackground(revision) {
            let release;
            const wait = new Promise(resolve => { release = resolve; });
            backgroundGates.set(revision, { wait, release });
          },
          releaseBackground(revision) { backgroundGates.get(revision).release(); },
          emitProfileUpdated(profile) { onProfileUpdated(clone(profile)); },
        };

        window.lion = {
          initialLanguage: language,
          initialTheme: { preference: 'dark', resolved: 'dark' },
          getInitial: async () => ({
            profiles: clone(profiles),
            states: clone(Object.values(states)),
            version: '1.13.3',
            update: { version: '1.17.1', status: 'available' },
            theme: { preference: 'dark', resolved: 'dark' },
            language,
            detachedWindows: clone(detachedWindows),
          }),
          onState: cb => { onState = cb; return () => {}; },
          onHostKey: () => () => {},
          onTheme: () => () => {},
          onAppearance: cb => { onAppearance = cb; return () => {}; },
          getBackgroundImage: async revision => {
            backgroundReads.push(revision);
            await backgroundGates.get(revision)?.wait;
            backgroundReplies.push(revision);
            return Uint8Array.from(atob(
              'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGOoXffpPwAG5gMdbeS1iAAAAABJRU5ErkJggg==',
            ), char => char.charCodeAt(0));
          },
          onLanguage: cb => { onLanguage = cb; return () => {}; },
          onShutdown: cb => { window.detachedMock.shutdown = cb; return () => {}; },
          onQuitRequested: cb => { window.detachedMock.quit = cb; return () => {}; },
          onDraftReview: cb => { window.detachedMock.review = cb; return () => {}; },
          reviewDrafts: async (action, id) => {
            window.detachedMock.calls.push(['reviewDrafts', action, id]);
            if (action !== 'check') return [];
            return Object.entries(snapshots).flatMap(([key, envelope]) => {
              const [kind, profileId] = key.split(':');
              if (kind !== 'files' || id && id !== profileId) return [];
              return envelope.snapshot.tabs.filter(tab => typeof tab.saved === 'string' && tab.text !== tab.saved)
                .map(tab => ({profileId, path:tab.path, detached:true, saving:false}));
            });
          },
          saveLocalCopy: async file => { window.detachedMock.calls.push(['localCopy', file]); return true; },
          confirmQuit: async () => { window.detachedMock.calls.push(['confirmedQuit']); },
          installUpdate: async () => { window.detachedMock.calls.push(['install']); throw Error('mock update failed'); },
          deleteProfile: async id => { window.detachedMock.calls.push(['remove', id]); },
          setTheme: async preference => ({ preference, resolved: preference === 'dark' ? 'dark' : 'light' }),
          setLanguage: async preference => ({ preference, resolved: preference === 'en' ? 'en' : 'zh' }),
          listTerminals: async profileId => {
            window.detachedMock.calls.push(['listTerminals', profileId]);
            return clone(sessions[profileId] || []);
          },
          openTerminal: async (profileId, cols, rows) => {
            const session = { id: `${profileId}-new`, profileId, title: '终端 2', defaultTitleNumber: 2, status: 'running', exitCode: null, error: null, cols, rows };
            sessions[profileId].push(session);
            terminalBaseOffsets[session.id] = 0;
            terminalBuffers[session.id] = new TextEncoder().encode(`${profileId} prompt$ `);
            if (openHook) openHook(session, window.detachedMock);
            return clone(session);
          },
          readTerminal: async (profileId, id, cursor) => {
            if (readGatePromise) await readGatePromise;
            if (readHooks[id]) readHooks[id](cursor, window.detachedMock);
            const session = (sessions[profileId] || []).find(s => s.id === id);
            const base = terminalBaseOffsets[id] || 0;
            const buf = terminalBuffers[id] || new Uint8Array(0);
            const effectiveStart = Math.max(cursor, base);
            const offset = effectiveStart - base;
            const chunk = buf.subarray(offset, offset + 65536);
            return {
              data: encodeBytes(chunk),
              startCursor: effectiveStart,
              cursor: effectiveStart + chunk.length,
              endCursor: base + buf.length,
              session: clone(session),
            };
          },
          writeTerminal: async (profileId, id, data) => {
            const decoded = new TextDecoder().decode(Uint8Array.from(atob(data), ch => ch.charCodeAt(0)));
            window.detachedMock.calls.push(['writeTerminal', profileId, id, decoded]);
          },
          resizeTerminal: async () => {},
          renameTerminal: async (_pid, id, title) => ({ id, profileId: _pid, title, defaultTitleNumber: null, status: 'running', exitCode: null, error: null, cols: 80, rows: 24 }),
          closeTerminal: async () => {},
          onFiles: () => () => {},
          onFileDrop: () => () => {},
          setFileDropRegion: async () => {},
          fileRequest: async (action, args) => {
            window.detachedMock.calls.push(['fileRequest', action, args]);
            if (action === 'transfers') return [];
            if (action === 'list') {
              return {
                path: '/work',
                entries: [
                  { name: 'notes.txt', path: '/work/notes.txt', directory: false, symlink: false, size: 16, modified: 1700000000 },
                  { name: 'clean.txt', path: '/work/clean.txt', directory: false, symlink: false, size: 10, modified: 1700000000 },
                  { name: 'preview.png', path: '/work/preview.png', directory: false, symlink: false, size: 32, modified: 1700000000 },
                ],
              };
            }
            if (action === 'read') {
              if (args.path === '/work/preview.png') {
                return { kind: 'image', data: 'data:image/png;base64,iVBORw0KGgo=', encoding: 'base64', revision: 'img-1', size: 32 };
              }
              return { kind: 'text', text: 'original-content', encoding: 'utf-8', revision: 'rev-1', size: 16 };
            }
            if (action === 'save') {
              if (window.detachedMock.failSave) throw Error('Remote revision conflict');
              return { revision: 'rev-2', size: 16 };
            }
            throw Error(`unexpected action ${action}: ${JSON.stringify(args)}`);
          },
          openDetachedWindow: async (kind, profileId, snapshot) => {
            window.detachedMock.calls.push(['openDetachedWindow', kind, profileId, clone(snapshot)]);
            if (snapshot !== undefined && snapshot !== null) {
              snapshots[`${kind}:${profileId}`] = { revision: ++revSeq, snapshot: clone(snapshot) };
            }
            let entry = detachedWindows.find(w => w.kind === kind && w.profileId === profileId);
            if (!entry) {
              entry = { kind, profileId, label: `detached-${kind}-${++openSeq}` };
              detachedWindows.push(entry);
              onDetachedWindows(clone(detachedWindows));
            }
            return clone(entry);
          },
          reclaimDetachedWindow: async (kind, profileId) => {
            window.detachedMock.calls.push(['reclaimDetachedWindow', kind, profileId]);
            const key = `${kind}:${profileId}`;
            if (delayNextReclaim && delayNextReclaim.key === key) {
              const wait = delayNextReclaim.ms;
              delayNextReclaim = null;
              await new Promise(resolve => setTimeout(resolve, wait));
            }
            const idx = detachedWindows.findIndex(w => w.kind === kind && w.profileId === profileId);
            if (idx >= 0) {
              detachedWindows.splice(idx, 1);
              onDetachedWindows(clone(detachedWindows));
            }
            // Non-destructive until commitDetachedSnapshot is called!
            return clone(snapshots[key] ?? null);
          },
          peekDetachedSnapshot: async (kind, profileId) => {
            window.detachedMock.calls.push(['peekDetachedSnapshot', kind, profileId]);
            return clone(snapshots['seed'] ?? snapshots[`${kind}:${profileId}`] ?? null);
          },
          commitDetachedSnapshot: async (kind, profileId, revision) => {
            window.detachedMock.calls.push(['commitDetachedSnapshot', kind, profileId, revision]);
            const key = `${kind}:${profileId}`;
            if (snapshots[key]?.revision === revision) {
              delete snapshots[key];
              return true;
            }
            if (snapshots['seed']?.revision === revision) {
              delete snapshots['seed'];
              return true;
            }
            return false;
          },
          focusMainWindow: async () => {
            window.detachedMock.calls.push(['focusMainWindow']);
          },
          saveDetachedSnapshot: async snapshot => {
            window.detachedMock.calls.push(['saveDetachedSnapshot', clone(snapshot)]);
          },
          ackDetachedFlush: async (token, snapshot) => {
            window.detachedMock.calls.push(['ackDetachedFlush', token, clone(snapshot)]);
          },
          onDetachedWindows: cb => { onDetachedWindows = cb; return () => {}; },
          onDetachedFlush: cb => { onDetachedFlush = cb; return () => {}; },
          onDetachedCloseRequest: cb => { onDetachedCloseRequest = cb; return () => {}; },
          onProfileUpdated: cb => { onProfileUpdated = cb; return () => {}; },
        };
      }, initialDetachedSnapshot);
    };

    async function applyDetachedAppearance(page) {
      await page.evaluate(() => window.detachedMock.emitAppearance({
        skin: 'slate', revision: 1, background: { file: 'background.png', opacity: 67, blur: 75, revision: 1 },
      }));
      await page.waitForFunction(() => document.documentElement.dataset.hasBg === 'true');
      assert.equal(await page.locator('html').getAttribute('data-skin'), 'slate');
      assert.equal(await page.locator('meta[name="theme-color"]').getAttribute('content'), '#22252d');
      assert.equal(await page.locator('html').evaluate(el => el.style.getPropertyValue('--app-bg-blur')), '30px');
      const source = await page.locator('.app-background img').getAttribute('src');
      await page.evaluate(() => window.detachedMock.emitAppearance({
        skin: 'slate', revision: 2, background: { file: 'background.png', opacity: 42, blur: 25, revision: 1 },
      }));
      assert.equal(await page.locator('.app-background img').getAttribute('src'), source);
      assert.equal(await page.locator('.app-background img').evaluate(img => getComputedStyle(img).opacity), '0.42');
      assert.equal(await page.locator('html').evaluate(el => el.style.getPropertyValue('--app-bg-blur')), '10px');
    }

    async function clearDetachedAppearance(page, replaceFirst = false) {
      await page.evaluate(() => {
        window.detachedMock.holdBackground(2);
        window.detachedMock.emitAppearance({
          skin: 'slate', revision: 3, background: { file: 'background-old.png', opacity: 42, revision: 2 },
        });
      });
      await page.waitForFunction(() => window.detachedMock.backgroundReads.includes(2));
      assert.equal(await page.evaluate(() => window.detachedMock.backgroundReplies.includes(2)), false);
      if (replaceFirst) {
        const image = page.locator('.app-background img');
        const previous = await image.getAttribute('src');
        await page.evaluate(() => window.detachedMock.emitAppearance({
          skin: 'slate', revision: 4, background: { file: 'background-new.png', opacity: 42, revision: 3 },
        }));
        await page.waitForFunction(src => document.querySelector('.app-background img')?.getAttribute('src') !== src, previous);
        const latest = await image.getAttribute('src');
        const blobs = await page.evaluate(() => window.detachedMock.backgroundBlobCount());
        await page.evaluate(() => window.detachedMock.releaseBackground(2));
        await page.waitForFunction(() => window.detachedMock.backgroundReplies.includes(2));
        assert.equal(await page.evaluate(() => window.detachedMock.backgroundBlobCount()), blobs);
        assert.equal(await image.getAttribute('src'), latest);
      }
      await page.evaluate(() => {
        window.detachedMock.emitAppearance({
          skin: 'classic', revision: 5, background: { file: null, opacity: 42, revision: 4 },
        });
      });
      if (!replaceFirst) {
        const blobs = await page.evaluate(() => window.detachedMock.backgroundBlobCount());
        await page.evaluate(() => window.detachedMock.releaseBackground(2));
        await page.waitForFunction(() => window.detachedMock.backgroundReplies.includes(2));
        assert.equal(await page.evaluate(() => window.detachedMock.backgroundBlobCount()), blobs);
      }
      assert.equal(await page.locator('html').getAttribute('data-skin'), 'classic');
      assert.equal(await page.locator('html').getAttribute('data-has-bg'), null);
    }

    // 1. Test main window: detach -> return to workspace -> reclaim on tool click & sidebar switch -> Option A draft stash/restore
    const mainPage = await browser.newPage({ locale: 'zh-CN', viewport: { width: 1380, height: 920 } });
    attachErrorListeners(mainPage);
    await setupRoutes(mainPage);
    await installMock(mainPage);
    await mainPage.goto(origin);
    await mainPage.waitForSelector('[data-testid="tool-terminal"]');

    // Open terminal -> check detach button -> detach -> back to workspace & SessionPane unmounted
    await mainPage.click('[data-testid="tool-terminal"]');
    await mainPage.waitForSelector('[data-testid="terminal-detach"]');
    await mainPage.waitForSelector('#terminal-pane-alpha-1');
    await mainPage.click('[data-testid="terminal-detach"]');
    await mainPage.waitForSelector('[data-testid="tools-card"]');
    assert.equal(await mainPage.locator('#terminal-pane-alpha-1').count(), 0, 'main window must unmount detached TerminalSessionPane');

    // Simulate a second terminal opened in the detached window, then reclaim via clicking tool-terminal
    await mainPage.evaluate(() => {
      window.detachedMock.sessions.alpha.push({ id: 'alpha-2', profileId: 'alpha', title: '终端 2', defaultTitleNumber: 2, status: 'running', exitCode: null, error: null, cols: 80, rows: 24 });
      window.detachedMock.setSnapshot('terminal', 'alpha', { activeId: 'alpha-2' });
    });
    await mainPage.click('[data-testid="tool-terminal"]');
    await mainPage.waitForSelector('#terminal-pane-alpha-2');
    const selectedAlphaTab = await mainPage.getAttribute('[data-terminal-id="alpha-2"]', 'aria-selected');
    assert.equal(selectedAlphaTab, 'true', 'reclaim should restore active terminal tab from detached snapshot');

    // Switch to beta while staying on terminal view, detach beta, go back to alpha terminal, then click beta in sidebar -> auto reclaim beta
    await mainPage.click('button.server-item:has-text("Beta 服务器")');
    await mainPage.waitForSelector('#terminal-pane-beta-1');
    await mainPage.click('[data-testid="terminal-detach"]');
    await mainPage.waitForSelector('[data-testid="tools-card"]');
    await mainPage.click('button.server-item:has-text("Alpha 服务器")');
    await mainPage.click('[data-testid="tool-terminal"]');
    await mainPage.waitForSelector('#terminal-pane-alpha-2');
    await mainPage.click('button.server-item:has-text("Beta 服务器")');
    await mainPage.waitForSelector('#terminal-pane-beta-1');
    const reclaimCalls = await mainPage.evaluate(() => window.detachedMock.calls.filter(c => c[0] === 'reclaimDetachedWindow'));
    assert.ok(reclaimCalls.some(c => c[1] === 'terminal' && c[2] === 'beta'), 'switching servers while in terminal view must reclaim beta');

    // File manager compact snapshot + detach + Option A unsaved draft recovery + rapid switch preservation
    await mainPage.click('[data-testid="terminal-back"]');
    await mainPage.click('button.server-item:has-text("Alpha 服务器")');
    await mainPage.click('[data-testid="tool-files"]');
    await mainPage.waitForSelector('[data-testid="files-detach"]');
    await mainPage.click('[data-file-path="/work/clean.txt"]');
    await mainPage.waitForSelector('.files-tab');
    await mainPage.click('[data-file-path="/work/preview.png"]');
    await mainPage.waitForSelector('.files-image img');
    await mainPage.click('[data-file-path="/work/notes.txt"]');
    await mainPage.waitForSelector('.cm-content[aria-label="/work/notes.txt"]');
    await mainPage.locator('.cm-content[aria-label="/work/notes.txt"]').click();
    await mainPage.keyboard.type('unsaved-line ');
    await mainPage.waitForSelector('.files-dirty');

    await mainPage.click('[data-testid="files-detach"]');
    await mainPage.waitForSelector('[data-testid="tools-card"]');
    const openFileDetachCall = await mainPage.evaluate(() => window.detachedMock.calls.find(c => c[0] === 'openDetachedWindow' && c[1] === 'files'));
    const detachedTabs = openFileDetachCall?.[3]?.tabs || [];
    const cleanSnapTab = detachedTabs.find(t => t.path === '/work/clean.txt');
    const imgSnapTab = detachedTabs.find(t => t.path === '/work/preview.png');
    const dirtySnapTab = detachedTabs.find(t => t.path === '/work/notes.txt');
    assert.equal(cleanSnapTab?.clean, true, 'clean text tab uses compact clean marker');
    assert.equal('saved' in (cleanSnapTab || {}), false, 'clean text tab omits duplicate saved field');
    assert.equal('data' in (imgSnapTab || {}), false, 'image tab omits base64 data in snapshot');
    assert.ok(dirtySnapTab?.text.includes('unsaved-line'), 'detachFiles must capture unsaved draft text');
    const review = mainPage.getByTestId('draft-review');
    await mainPage.evaluate(() => window.detachedMock.quit());
    await review.waitFor();
    assert.match(await review.innerText(), /notes.txt/);
    await review.getByRole('button', { name: '另存到本地', exact: true }).click();
    await review.getByText('已保存副本').waitFor();
    assert.ok(await mainPage.evaluate(() => window.detachedMock.calls.some(c => c[0] === 'localCopy' && c[1].text.includes('unsaved-line'))));
    await mainPage.keyboard.press('Escape');
    await review.waitFor({state:'hidden'});
    assert.equal(await mainPage.evaluate(() => window.detachedMock.calls.some(c => c[0] === 'confirmedQuit')), false);

    // Simulate rapid switch while already in files view: enter files on Beta first, switch to Alpha with delayed reclaim, immediately switch back to Beta before Alpha resolves, then return to Alpha -> Alpha's unsaved draft & image tab must still restore and image reloads!
    await mainPage.click('button.server-item:has-text("Beta 服务器")');
    await mainPage.click('[data-testid="tool-files"]');
    await mainPage.waitForSelector('.files-page');
    await mainPage.evaluate(() => window.detachedMock.setDelayReclaim('files:alpha', 150));
    await mainPage.click('button.server-item:has-text("Alpha 服务器")');
    await mainPage.click('button.server-item:has-text("Beta 服务器")');
    await mainPage.waitForFunction(() => document.querySelector('.files-status-end')?.textContent?.includes('Beta'));
    await mainPage.click('button.server-item:has-text("Alpha 服务器")');
    await mainPage.waitForSelector('.files-tab .files-dirty');
    const editorText = await mainPage.locator('.cm-content[aria-label="/work/notes.txt"]').textContent();
    assert.ok(editorText.includes('unsaved-line'), 'rapid server switch must never drop Option A unsaved draft');
    await mainPage.click('.files-tab:has-text("preview.png")');
    await mainPage.waitForSelector('.files-image img[src^="data:image/png"]');
    const committedAlpha = await mainPage.evaluate(() => !('files:alpha' in window.detachedMock.snapshots));
    assert.equal(committedAlpha, true, 'snapshot must be committed after actual restoration');

    // Test workspace -> click tool-files (delayed reclaim) -> immediately click beta while still on workspace
    await mainPage.click('[data-testid="files-back"]');
    await mainPage.waitForSelector('[data-testid="tools-card"]');
    await mainPage.evaluate(() => {
      window.detachedMock.setSnapshot('files', 'alpha', {
        path: '/work', input: '/work', expanded: [], selected: [], active: '/work/notes.txt', sidebarWidth: 300,
        tabs: [{ kind: 'text', path: '/work/notes.txt', name: 'notes.txt', text: 'still-safe-draft', saved: 'original-content', encoding: 'utf-8', revision: 'rev-1', size: 16, zoom: 1 }],
      });
      window.detachedMock.setDelayReclaim('files:alpha', 180);
    });
    await mainPage.click('[data-testid="tool-files"]');
    await mainPage.click('button.server-item:has-text("Beta 服务器")');
    await mainPage.waitForTimeout(250);
    assert.equal(await mainPage.locator('[data-testid="tools-card"]').isVisible(), true, 'switching server from workspace while reclaim is in flight must stay on workspace');
    assert.equal(await mainPage.locator('[data-testid="files-page"]').isVisible(), false, 'must not open stale files view on newly selected server');
    await mainPage.click('button.server-item:has-text("Alpha 服务器")');
    await mainPage.click('[data-testid="tool-files"]');
    await mainPage.waitForFunction(() => document.querySelector('.cm-content[aria-label="/work/notes.txt"]')?.textContent?.includes('still-safe-draft'));
    // Ensure every destructive entry point checks all matching editors, even when hidden.
    await mainPage.getByTestId('files-back').click();
    await mainPage.getByTestId('install-update').click();
    await review.waitFor();
    assert.equal(await mainPage.evaluate(() => window.detachedMock.calls.some(c => c[0] === 'install')), false);
    await review.getByTestId('draft-discard').click();
    await mainPage.waitForFunction(() => window.detachedMock.calls.some(c => c[0] === 'install'));
    await mainPage.getByRole('button', {name:'移除设备',exact:true}).click();
    await mainPage.getByRole('button', {name:'确认移除',exact:true}).click();
    await review.waitFor();
    assert.match(await review.innerText(), /移除设备前保存/);
    await review.getByText('取消').click();
    assert.equal(await mainPage.evaluate(() => window.detachedMock.calls.some(c => c[0] === 'remove')), false);
    await mainPage.evaluate(() => { window.detachedMock.failSave = true; window.detachedMock.quit(); });
    await review.getByTestId('draft-save').click();
    await review.getByRole('alert').waitFor();
    assert.match(await review.innerText(), /revision conflict/);
    assert.equal(await mainPage.evaluate(() => window.detachedMock.calls.some(c => c[0] === 'confirmedQuit')), false);
    await mainPage.evaluate(() => { window.detachedMock.failSave = false; });
    await review.getByTestId('draft-save').click();
    await mainPage.waitForFunction(() => window.detachedMock.calls.some(c => c[0] === 'confirmedQuit'));
    await mainPage.getByTestId('shutdown-overlay').waitFor();
    assert.equal(await mainPage.locator('.app-shell').evaluate(el => el.inert), true);
    assert.ok(await mainPage.evaluate(() => window.detachedMock.calls.some(c => c[0] === 'fileRequest' && c[1] === 'save' && c[2].text === 'still-safe-draft')));
    await mainPage.close();

    // 2. Test standalone detached terminal URL + live profile rename + multi-chunk tmux query replay suppression
    const termPage = await browser.newPage({ locale: 'zh-CN', viewport: { width: 1120, height: 760 } });
    attachErrorListeners(termPage);
    await setupRoutes(termPage);
    await installMock(termPage, { activeId: 'alpha-1' });
    await termPage.addInitScript(() => {
      const queries = '\x1b[c\x1b[>c\x1b]10;?\x07\x1b]11;?\x07\x1b[6n';
      const padding = 'inflating: dataset/file.bin\r\n'.repeat(2800); // > 64 KiB for 2-chunk replay
      window.detachedMock.setTerminalText('alpha-1', `${queries}${padding}${queries}[detached (from session zip)]\r\nbash-done$ `);
    });
    await termPage.goto(`${origin}/?detached=terminal&profileId=alpha`);
    await termPage.waitForSelector('.terminal-page.detached-mode #terminal-pane-alpha-1');
    await termPage.waitForFunction(() => document.querySelector('#terminal-pane-alpha-1 .xterm-rows')?.textContent?.includes('bash-done$'));
    await termPage.waitForTimeout(200);
    const replayWrites = await termPage.evaluate(() => window.detachedMock.calls.filter(c => c[0] === 'writeTerminal'));
    assert.deepEqual(replayWrites, [], 'replaying multi-chunk tmux queries must not leak DA/OSC responses to SSH PTY');

    // Once replay finishes, live queries MUST still emit DA1/OSC replies cleanly.
    await termPage.evaluate(() => window.detachedMock.appendTerminalText('alpha-1', '\x1b[c\x1b]10;?\x07'));
    await termPage.waitForFunction(() => {
      const writes = window.detachedMock.calls.filter(c => c[0] === 'writeTerminal').map(c => c[3]).join('');
      return writes.includes('1;2c') && writes.includes('10;rgb:');
    });
    assert.equal(await termPage.locator('.tool-page-toolbar').count(), 0, 'detached terminal hides back/detach toolbar');
    assert.equal(await termPage.locator('aside.sidebar').count(), 0, 'detached terminal hides main sidebar');
    assert.equal(await termPage.title(), 'Alpha 服务器 - 终端');
    await applyDetachedAppearance(termPage);
    const viewport = termPage.locator('.xterm-scrollable-element').first();
    assert.match(await viewport.evaluate(el => getComputedStyle(el).backgroundColor), /^rgba\(34, 37, 45, 0\.6[78]\d*\)$/);
    await clearDetachedAppearance(termPage, true);
    assert.equal(await viewport.evaluate(el => getComputedStyle(el).backgroundColor), 'rgb(8, 12, 18)');
    await termPage.evaluate(() => window.detachedMock.emitFlush('tok-term-1'));
    await termPage.waitForFunction(() => window.detachedMock.calls.some(c => c[0] === 'ackDetachedFlush' && c[1] === 'tok-term-1'));
    await termPage.evaluate(() => window.detachedMock.emitProfileUpdated({
      id: 'alpha', name: 'Alpha-Renamed', host: '127.0.0.1', port: 22, username: 'tester', authType: 'key', keyPath: '/fixture/key', autoReconnect: false,
      gpu: { enabled: false, intervalSec: 5, idleUtil: 5, idleMemoryMiB: 512, stableSamples: 2 }, tunnels: [],
    }));
    assert.equal(await termPage.title(), 'Alpha-Renamed - 终端');
    await termPage.evaluate(() => window.detachedMock.emitLanguage({ preference: 'en', resolved: 'en' }));
    assert.equal(await termPage.title(), 'Alpha-Renamed - Terminal');
    await termPage.close();

    // 2b. Verify chunk crossing replayTarget splits history from live queries, aborts dangling historical OSC,
    // preserves ?2004h bracketed paste enabled in livePart, and keeps UTF-8 characters split at replayTarget intact.
    const boundaryPage = await browser.newPage({ locale: 'zh-CN', viewport: { width: 1120, height: 760 } });
    attachErrorListeners(boundaryPage);
    await setupRoutes(boundaryPage);
    await installMock(boundaryPage, { activeId: 'alpha-1' });
    await boundaryPage.addInitScript(() => {
      const padding = 'inflating: dataset/file.bin\r\n'.repeat(2800); // > 64 KiB
      // Ends with unfinished historical OSC 10 query right at replayTarget.
      window.detachedMock.setTerminalText('alpha-1', `\x1b[c${padding}\x1b]10;?`);
      let hooked = false;
      window.detachedMock.setReadHook('alpha-1', (cursor, mock) => {
        if (!hooked && cursor >= 65536) {
          hooked = true;
          mock.holdReads();
          // Enabling ?2004h + live queries in livePart inside the chunk crossing replayTarget.
          mock.appendTerminalText('alpha-1', '\x07LIVE_OK\r\n\x1b[?2004h\x1b[c\x1b]10;?\x07');
        }
      });
    });
    await boundaryPage.goto(`${origin}/?detached=terminal&profileId=alpha`);
    await boundaryPage.waitForSelector('#terminal-pane-alpha-1 .xterm-screen');
    await boundaryPage.waitForFunction(() => document.querySelector('#terminal-pane-alpha-1 .xterm-rows')?.textContent?.includes('inflating: dataset/file.bin'));
    await boundaryPage.evaluate(() => {
      const ta = document.querySelector('#terminal-pane-alpha-1 textarea');
      ta.focus();
      const dt = new DataTransfer();
      dt.setData('text/plain', 'CLIP_MULTI\nLINE2');
      ta.dispatchEvent(new ClipboardEvent('paste', { clipboardData: dt, bubbles: true, cancelable: true }));
      window.detachedMock.releaseReads();
    });
    await boundaryPage.waitForFunction(() => document.querySelector('#terminal-pane-alpha-1 .xterm-rows')?.textContent?.includes('LIVE_OK'));
    await boundaryPage.waitForFunction(() => {
      const writes = window.detachedMock.calls.filter(c => c[0] === 'writeTerminal').map(c => c[3]).join('');
      return writes.includes('1;2c') && writes.includes('10;rgb:') && writes.includes('\x1b[200~');
    });
    await boundaryPage.waitForTimeout(150);
    const boundaryWrites = await boundaryPage.evaluate(() => window.detachedMock.calls.filter(c => c[0] === 'writeTerminal').map(c => c[3]).join(''));
    assert.equal(boundaryWrites.split('10;rgb:').length - 1, 1, 'dangling historical OSC at replayTarget must not emit a duplicate OSC reply when closed in next chunk');
    assert.equal(boundaryWrites.split('1;2c').length - 1, 1, 'historical DA1 must stay suppressed while cross-boundary live DA1 replies once');
    assert.ok(boundaryWrites.includes('\x1b[200~CLIP_MULTI\rLINE2\x1b[201~'), 'queued paste respects bracketed-paste enabled in livePart');
    await boundaryPage.close();

    const utf8Page = await browser.newPage({ locale: 'zh-CN', viewport: { width: 1120, height: 760 } });
    attachErrorListeners(utf8Page);
    await setupRoutes(utf8Page);
    await installMock(utf8Page, { activeId: 'alpha-1' });
    await utf8Page.addInitScript(() => {
      const prefix = new TextEncoder().encode('A'.repeat(65540));
      const initial = new Uint8Array(prefix.length + 1);
      initial.set(prefix);
      initial[prefix.length] = 0xe4; // First UTF-8 byte of '中' right at replayTarget
      window.detachedMock.setTerminalBytes('alpha-1', initial);
      let hooked = false;
      window.detachedMock.setReadHook('alpha-1', (cursor, mock) => {
        if (!hooked && cursor >= 65536) {
          hooked = true;
          const tail = new TextEncoder().encode('文SPLIT_OK\r\n\x1b[c');
          const cont = new Uint8Array(2 + tail.length);
          cont[0] = 0xb8;
          cont[1] = 0xad;
          cont.set(tail, 2);
          mock.appendTerminalBytes('alpha-1', cont);
        }
      });
    });
    await utf8Page.goto(`${origin}/?detached=terminal&profileId=alpha`);
    await utf8Page.waitForFunction(() => document.querySelector('#terminal-pane-alpha-1 .xterm-rows')?.textContent?.includes('中文SPLIT_OK'));
    await utf8Page.waitForFunction(() => window.detachedMock.calls.some(c => c[0] === 'writeTerminal' && c[3].includes('1;2c')));
    await utf8Page.close();

    // 2b-c1. Verify ESC+C1 OSC, split [0xc2]+[0x9b, 0x63], ESC+DEL, and CSI+C1 ST boundary transitions.
    const c1Page = await browser.newPage({ locale: 'zh-CN', viewport: { width: 1120, height: 760 } });
    attachErrorListeners(c1Page);
    await setupRoutes(c1Page);
    await installMock(c1Page, { activeId: 'alpha-1' });
    await c1Page.addInitScript(() => {
      const enc = new TextEncoder();
      const pad = new Uint8Array(65540).fill(0x41);
      const cleanBody = [
        ...enc.encode('COPY:'), 0xc2, 0xa9, 0x20,
        0x1b, 0xc2, 0x9d, ...enc.encode('10;?'), 0x07,
        0x1b, 0x5b, 0x31, 0xc2, 0x9c, // CSI terminated by C1 ST returns to ground cleanly
        0x1b, 0x7f, // ESC + DEL stays in esc state -> must abort at replayTarget
      ];
      const fullA = new Uint8Array(pad.length + cleanBody.length);
      fullA.set(pad);
      fullA.set(cleanBody, pad.length);
      window.detachedMock.setTerminalBytes('alpha-1', fullA);
      let step = 0;
      window.detachedMock.setReadHook('alpha-1', (cursor, mock) => {
        if (step === 0 && cursor >= 65536) {
          step = 1;
        } else if (step === 1 && cursor >= fullA.length) {
          step = 2;
          mock.appendTerminalText('alpha-1', '[c\r\nC1_DONE\r\n\x1b[c');
        }
      });
    });
    await c1Page.goto(`${origin}/?detached=terminal&profileId=alpha`);
    await c1Page.waitForFunction(() => document.querySelector('#terminal-pane-alpha-1 .xterm-rows')?.textContent?.includes('C1_DONE'));
    await c1Page.waitForFunction(() => window.detachedMock.calls.some(c => c[0] === 'writeTerminal' && c[3].includes('1;2c')));
    await c1Page.waitForTimeout(150);
    const c1Text = await c1Page.locator('#terminal-pane-alpha-1 .xterm-rows').textContent();
    assert.ok(c1Text.includes('COPY:©'), 'completed 2-byte UTF-8 remains intact');
    const c1Writes = await c1Page.evaluate(() => window.detachedMock.calls.filter(c => c[0] === 'writeTerminal').map(c => c[3]).join(''));
    assert.equal(c1Writes.split('1;2c').length - 1, 1, 'ESC+DEL at replayTarget followed by live [c must not emit duplicate DA1 reply');
    assert.ok(!c1Writes.includes('10;rgb:'), 'ESC+C1 OSC must stay suppressed');
    await c1Page.close();

    // 2b-c1-split: Verify CSI+C1 ST followed by split printable '中' keeps '中' intact, and split [0xc2]+[0x9b, 0x63] stays suppressed.
    const c1SplitPage = await browser.newPage({ locale: 'zh-CN', viewport: { width: 1120, height: 760 } });
    attachErrorListeners(c1SplitPage);
    await setupRoutes(c1SplitPage);
    await installMock(c1SplitPage, { activeId: 'alpha-1' });
    await c1SplitPage.addInitScript(() => {
      const enc = new TextEncoder();
      const pad = new Uint8Array(65540).fill(0x41);
      // History ends cleanly after CSI + C1 ST (0xc2, 0x9c) + first UTF-8 byte 0xe4 of '中'.
      const seq = [0x1b, 0x5b, 0x31, 0xc2, 0x9c, 0xe4];
      const hist = new Uint8Array(pad.length + seq.length);
      hist.set(pad);
      hist.set(seq, pad.length);
      window.detachedMock.setTerminalBytes('alpha-1', hist);
      let step = 0;
      window.detachedMock.setReadHook('alpha-1', (cursor, mock) => {
        if (step === 0 && cursor >= 65536) {
          step = 1;
        } else if (step === 1 && cursor >= hist.length) {
          step = 2;
          mock.appendTerminalBytes('alpha-1', [0xb8, 0xad, ...enc.encode('文_C1_ST_OK\r\n\x1b[c')]);
        }
      });
    });
    await c1SplitPage.goto(`${origin}/?detached=terminal&profileId=alpha`);
    await c1SplitPage.waitForFunction(() => document.querySelector('#terminal-pane-alpha-1 .xterm-rows')?.textContent?.includes('中文_C1_ST_OK'));
    await c1SplitPage.waitForFunction(() => window.detachedMock.calls.some(c => c[0] === 'writeTerminal' && c[3].includes('1;2c')));
    await c1SplitPage.close();

    const deferC2Page = await browser.newPage({ locale: 'zh-CN', viewport: { width: 1120, height: 760 } });
    attachErrorListeners(deferC2Page);
    await setupRoutes(deferC2Page);
    await installMock(deferC2Page, { activeId: 'alpha-1' });
    await deferC2Page.addInitScript(() => {
      const enc = new TextEncoder();
      const pad = new Uint8Array(65540).fill(0x41);
      const hist = new Uint8Array(pad.length + 1);
      hist.set(pad);
      hist[pad.length] = 0xc2; // Split C1 CSI introducer across Poll #2 -> Poll #3
      window.detachedMock.setTerminalBytes('alpha-1', hist);
      let step = 0;
      window.detachedMock.setReadHook('alpha-1', (cursor, mock) => {
        if (step === 0 && cursor >= 65536) {
          step = 1;
        } else if (step === 1 && cursor >= hist.length) {
          step = 2;
          mock.appendTerminalBytes('alpha-1', [0x9b, 0x63, ...enc.encode('\r\nDEFER_C2_OK\r\n\x1b[c')]);
        }
      });
    });
    await deferC2Page.goto(`${origin}/?detached=terminal&profileId=alpha`);
    await deferC2Page.waitForFunction(() => document.querySelector('#terminal-pane-alpha-1 .xterm-rows')?.textContent?.includes('DEFER_C2_OK'));
    await deferC2Page.waitForFunction(() => window.detachedMock.calls.some(c => c[0] === 'writeTerminal' && c[3].includes('1;2c')));
    await deferC2Page.waitForTimeout(150);
    const deferC2Writes = await deferC2Page.evaluate(() => window.detachedMock.calls.filter(c => c[0] === 'writeTerminal').map(c => c[3]).join(''));
    assert.equal(deferC2Writes.split('1;2c').length - 1, 1, 'deferred split [0xc2]+[0x9b,0x63] must not emit duplicate DA1 reply');
    await deferC2Page.close();

    // 2c. Verify ring-buffer wrap with chunk-1 unfinished OSC unlocks cleanly and queues IME + async clipboard + keys in order.
    const wrapPage = await browser.newPage({ locale: 'zh-CN', viewport: { width: 1120, height: 760 } });
    attachErrorListeners(wrapPage);
    await setupRoutes(wrapPage);
    await installMock(wrapPage, { activeId: 'alpha-1' });
    await wrapPage.addInitScript(() => {
      Object.defineProperty(navigator, 'clipboard', {
        value: {
          readText: () => new Promise(resolve => setTimeout(() => resolve('CLIP_LINE\n'), 250)),
          writeText: async () => {},
        },
        configurable: true,
      });
      const oscHead = '\x1b]10;?';
      const firstPad = 'W'.repeat(65536 - 3 - oscHead.length);
      // Put unfinished OSC right at the end of chunk 1 (byte 65536) so xterm parses it before wrap!
      window.detachedMock.setTerminalText('alpha-1', `\x1b[c${firstPad}${oscHead}${'Z'.repeat(8192)}`);
      window.detachedMock.holdReads();
      let wrapped = false;
      window.detachedMock.setReadHook('alpha-1', (cursor, mock) => {
        if (!wrapped && cursor >= 65536) {
          wrapped = true;
          // Wrap monotonically past replayTarget (73728) -> 65536 + 32768 = 98304
          mock.truncateTerminalBuffer('alpha-1', cursor + 32768, '\x07AFTER_WRAP\r\n\x1b[c');
        }
      });
    });
    await wrapPage.goto(`${origin}/?detached=terminal&profileId=alpha`);
    await wrapPage.waitForSelector('#terminal-pane-alpha-1 .xterm-screen');
    await wrapPage.waitForSelector('#terminal-pane-alpha-1 textarea', { state: 'attached' });
    await wrapPage.evaluate(() => document.querySelector('#terminal-pane-alpha-1 textarea').focus());
    await wrapPage.keyboard.type('hi');
    await wrapPage.keyboard.insertText('中文');
    // Test canceled composition with empty data while interim textarea value exists.
    await wrapPage.evaluate(() => {
      const ta = document.querySelector('#terminal-pane-alpha-1 textarea');
      ta.dispatchEvent(new CompositionEvent('compositionstart', { bubbles: true }));
      ta.value = 'interim';
      ta.dispatchEvent(new CompositionEvent('compositionend', { data: '', bubbles: true }));
    });
    await wrapPage.keyboard.press('Control+Shift+KeyV');
    await wrapPage.keyboard.press('Enter');
    await wrapPage.evaluate(() => {
      const dt = new DataTransfer();
      dt.setData('text/plain', 'paste\n');
      document.querySelector('#terminal-pane-alpha-1 textarea').dispatchEvent(new ClipboardEvent('paste', { clipboardData: dt, bubbles: true, cancelable: true }));
      // Start an active composition before replay unlocks, then finish it after unlock!
      const ta = document.querySelector('#terminal-pane-alpha-1 textarea');
      ta.dispatchEvent(new CompositionEvent('compositionstart', { bubbles: true }));
      ta.value = 'yu';
      ta.dispatchEvent(new CompositionEvent('compositionupdate', { data: 'yu', bubbles: true }));
    });
    const heldWrites = await wrapPage.evaluate(() => window.detachedMock.calls.filter(c => c[0] === 'writeTerminal'));
    assert.deepEqual(heldWrites, [], 'user typing, IME, and paste stay queued while replay is still active');
    await wrapPage.evaluate(() => window.detachedMock.releaseReads());
    await wrapPage.waitForFunction(() => document.querySelector('#terminal-pane-alpha-1 .xterm-rows')?.textContent?.includes('AFTER_WRAP'));
    // While clipboard readText (250ms) is STILL pending, live 1;2c DA1 reply must arrive immediately without waiting for clipboard!
    await wrapPage.waitForFunction(() => {
      const writes = window.detachedMock.calls.filter(c => c[0] === 'writeTerminal').map(c => c[3]).join('');
      return writes.includes('1;2c') && !writes.includes('CLIP_LINE');
    });
    // Simulate Backspace during composition + commit '语' after replay unlocked.
    await wrapPage.evaluate(() => {
      const ta = document.querySelector('#terminal-pane-alpha-1 textarea');
      ta.dispatchEvent(new KeyboardEvent('keydown', { key: 'Backspace', keyCode: 8, bubbles: true, cancelable: true }));
      ta.value = '语';
      ta.dispatchEvent(new CompositionEvent('compositionend', { data: '语', bubbles: true }));
    });
    await wrapPage.waitForFunction(() => {
      const writes = window.detachedMock.calls.filter(c => c[0] === 'writeTerminal').map(c => c[3]).join('');
      return writes.includes('1;2c') && writes.includes('hi中文CLIP_LINE\r\rpaste\r语');
    });
    const wrapText = await wrapPage.locator('#terminal-pane-alpha-1 .xterm-rows').textContent();
    assert.ok(wrapText.includes('较早的输出已超出缓冲范围'), 'ring-buffer wrap shows truncation banner');
    const wrapWrites = await wrapPage.evaluate(() => window.detachedMock.calls.filter(c => c[0] === 'writeTerminal').map(c => c[3]).join(''));
    assert.ok(!wrapWrites.includes('10;rgb:'), 'dangling historical OSC parsed in chunk 1 before wrap must be aborted cleanly');
    assert.ok(!wrapWrites.includes('interim'), 'canceled composition must not emit interim textarea text');
    assert.ok(!wrapWrites.includes('\x7f'), 'spanning composition Backspace must not leak DEL');
    await wrapPage.close();

    // 2d. Verify newly opened shells answer startup DA/OSC queries immediately on Poll #1.
    const freshPage = await browser.newPage({ locale: 'zh-CN', viewport: { width: 1120, height: 760 } });
    attachErrorListeners(freshPage);
    await setupRoutes(freshPage);
    await installMock(freshPage, { activeId: 'alpha-1' });
    await freshPage.addInitScript(() => {
      window.detachedMock.setOpenHook((session, mock) => {
        mock.setTerminalText(session.id, '\x1b[c\x1b]10;?\x07FRESH_SHELL$ ');
      });
    });
    await freshPage.goto(`${origin}/?detached=terminal&profileId=alpha`);
    await freshPage.waitForSelector('[data-testid="terminal-add"]');
    await freshPage.click('[data-testid="terminal-add"]');
    await freshPage.waitForFunction(() => document.querySelector('#terminal-pane-alpha-new .xterm-rows')?.textContent?.includes('FRESH_SHELL$'));
    await freshPage.waitForFunction(() => {
      const writes = window.detachedMock.calls.filter(c => c[0] === 'writeTerminal' && c[2] === 'alpha-new').map(c => c[3]).join('');
      return writes.includes('1;2c') && writes.includes('10;rgb:');
    });
    await freshPage.close();

    // 3. Test standalone detached files URL while initially disconnected -> reconnect loads tree + preserves Option A draft + real gesture beforeunload suppression
    const filesPage = await browser.newPage({ locale: 'zh-CN', viewport: { width: 1120, height: 760 } });
    attachErrorListeners(filesPage);
    await setupRoutes(filesPage);
    await installMock(filesPage, {
      path: '/work',
      input: '/work',
      expanded: [],
      selected: ['/work/notes.txt'],
      active: '/work/notes.txt',
      sidebarWidth: 300,
      tabs: [{
        path: '/work/notes.txt',
        name: 'notes.txt',
        kind: 'text',
        text: 'draft-from-detached',
        saved: 'original-content',
        encoding: 'utf-8',
        revision: 'rev-1',
        size: 16,
        zoom: 1,
      }],
    });
    await filesPage.addInitScript(() => {
      // Force initial offline status before first getInitial renders FileWorkspace.
      const origLion = window.lion;
      const origGetInitial = origLion.getInitial.bind(origLion);
      origLion.getInitial = async () => {
        const res = await origGetInitial();
        res.states[0].status = 'disconnected';
        return res;
      };
    });
    await filesPage.goto(`${origin}/?detached=files&profileId=alpha`);
    await filesPage.waitForSelector('.files-page.detached-mode .files-dirty');
    assert.equal(await filesPage.locator('.files-row').count(), 0, 'offline restore keeps tree empty until connected');
    await filesPage.evaluate(() => window.detachedMock.setStatus('alpha', 'connected'));
    await filesPage.waitForSelector('.files-row[data-file-path="/work/notes.txt"]');
    const restoredOfflineDraft = await filesPage.locator('.cm-content').textContent();
    assert.ok(restoredOfflineDraft.includes('draft-from-detached'), 'reconnect tree load must keep Option A unsaved draft');

    assert.equal(await filesPage.locator('.tool-page-toolbar').count(), 0, 'detached files hides toolbar');
    assert.equal(await filesPage.locator('aside.sidebar').count(), 0, 'detached files hides sidebar');
    assert.equal(await filesPage.title(), 'Alpha 服务器 - 文件管理器');
    await applyDetachedAppearance(filesPage);
    for (const selector of ['.cm-editor', '.cm-gutters']) {
      const alpha = await filesPage.locator(selector).first().evaluate(el => {
        const canvas = document.createElement('canvas');
        const ctx = canvas.getContext('2d');
        if (el.matches('.cm-gutters')) {
          ctx.fillStyle = getComputedStyle(el.closest('.cm-editor')).backgroundColor;
          ctx.fillRect(0, 0, 1, 1);
        }
        ctx.fillStyle = getComputedStyle(el).backgroundColor;
        ctx.fillRect(0, 0, 1, 1);
        return ctx.getImageData(0, 0, 1, 1).data[3];
      });
      assert(alpha >= 158 && alpha <= 185, `${selector} keeps 62–72% opacity`);
    }
    const content = filesPage.locator('.cm-content').first();
    assert.equal(await content.evaluate(el => getComputedStyle(el).backgroundColor), 'rgba(0, 0, 0, 0)');
    await content.press('Home');
    await content.press('Shift+End');
    assert.notEqual(await filesPage.locator('.cm-selectionBackground').first().evaluate(el => getComputedStyle(el).backgroundColor), 'rgba(0, 0, 0, 0)');
    await clearDetachedAppearance(filesPage);
    await content.press('Control+End');
    await filesPage.keyboard.insertText('-last');
    // Request a flush immediately, without waiting for the debounced auto-snapshot.
    await filesPage.evaluate(() => window.detachedMock.emitCloseRequest('tok-close-1'));
    await filesPage.waitForFunction(() => window.detachedMock.calls.some(c => c[0] === 'ackDetachedFlush' && c[1] === 'tok-close-1'));
    const ackCall = await filesPage.evaluate(() => window.detachedMock.calls.find(c => c[0] === 'ackDetachedFlush' && c[1] === 'tok-close-1'));
    assert.equal(ackCall[2].tabs[0].text, 'draft-from-detached-last', 'close request must flush Option A unsaved draft');
    await filesPage.evaluate(() => window.detachedMock.review({action:'check',token:'test-review'}));
    await filesPage.waitForFunction(() => window.detachedMock.calls.some(c => c[0] === 'ackDetachedFlush' && c[1] === 'test-review'));
    assert.ok(await filesPage.locator('.detached-shell').evaluate(el => el.inert));
    await filesPage.evaluate(() => window.detachedMock.review({action:'save',token:'test-save'}));
    await filesPage.waitForFunction(() => window.detachedMock.calls.some(c => c[0] === 'ackDetachedFlush' && c[1] === 'test-save' && c[2].tabs[0].clean));
    await filesPage.evaluate(() => window.detachedMock.review({action:'release'}));
    assert.equal(await filesPage.locator('.files-dirty').count(), 0);
    await filesPage.evaluate(() => window.detachedMock.shutdown({phase:'closing',message:'mock'}));
    assert.ok(await filesPage.locator('.detached-shell').evaluate(el => el.inert));
    await filesPage.evaluate(() => window.detachedMock.shutdown(null));
    assert.equal(await filesPage.locator('.detached-shell').evaluate(el => el.inert), false, 'failed update unfreezes the detached editor');

    // User gesture inside the page so browser would evaluate beforeunload if a listener existed
    await filesPage.locator('.files-tab').first().click();
    let dialogFired = false;
    filesPage.on('dialog', async d => { dialogFired = true; await d.dismiss(); });
    await filesPage.close({ runBeforeUnload: true });
    assert.equal(filesPage.isClosed(), true, 'detached files window must close cleanly');
    assert.equal(dialogFired, false, 'detached files window must never block close with beforeunload prompt');

    assert.deepEqual(cspErrors, [], `unexpected CSP errors: ${cspErrors.join('; ')}`);
    assert.deepEqual(errors, [], `unexpected page errors: ${errors.join('; ')}`);
    console.log(JSON.stringify({ ok: true, detachedTerminal: true, detachedFiles: true, autoReclaim: true, optionADraftStash: true, rapidSwitchPreserved: true, offlineThenConnectRestored: true }));
  } finally {
    await browser.close();
  }
})();
