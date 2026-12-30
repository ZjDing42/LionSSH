'use strict';
// Renderer checks use an injected API; no native service or remote host is contacted.
const { chromium } = require('playwright');
const fs = require('node:fs/promises');
const path = require('node:path');
const { pathToFileURL } = require('node:url');
const assert = require('node:assert/strict');
const root = path.resolve(__dirname, '..');
const output = path.join(root, 'test-output');
const fixtureUrl = pathToFileURL(path.join(root, 'dist/index.html')).href;
const resizeStorageKey = 'lion-slurm-card-height';
const chromeOptions = { channel: 'chrome', headless: true, args: ['--allow-file-access-from-files'] };

async function installMockApi(page) {
  await page.addInitScript(() => {
    const state = {
      profileId: 'slurm-ui', status: 'connected',
      gpu: { status: 'ready', availability: 'absent', cards: [], idleCount: 0, total: 0, intervalSec: 5 },
      slurm: { availability: 'available', status: 'ready', scope: 'mine', intervalSec: 30, lastUpdated: Date.now(), jobs: [] },
      tunnels: [], events: [],
    };
    const ownJobs = [
      { id: '167981', partition: 'gpu', name: 'train_model', user: 'user', stateCode: 'R', stateLabel: '运行中', stateTone: 'positive', elapsed: '2-03:11:05', nodes: 1, gpuIndices: [0, 2, 5], nodeList: 'gpu01', reasonCode: '', reasonLabel: '' },
      { id: '167986_[1-40%4]', partition: 'gpu-long', name: 'very_long_training_experiment_name_for_array_jobs', user: 'user', stateCode: 'PD', stateLabel: '排队中', stateTone: 'pending', elapsed: '0:00', nodes: 1, nodeList: '', reasonCode: 'Resources', reasonLabel: '等待可用资源' },
      { id: '167987', partition: 'gpu', name: 'compare', user: 'user', stateCode: 'PD', stateLabel: '排队中', stateTone: 'pending', elapsed: '0:00', nodes: 2, nodeList: '', reasonCode: 'QOSMaxGRESPerUser', reasonLabel: '达到服务质量规定的用户通用资源上限' },
    ];
    const allJobs = [...ownJobs, { id: '167988', partition: 'compute', name: 'simulation', user: 'colleague', stateCode: 'CF', stateLabel: '配置中', stateTone: 'pending', elapsed: '0:01', nodes: 2, nodeList: 'node[01-02]', reasonCode: '', reasonLabel: '' }];
    const profile = { id: state.profileId, name: '集群服务器', host: 'cluster.example', port: 22, username: 'user', authType: 'key', keyPath: 'C:\\Users\\user\\.ssh\\id_ed25519', autoReconnect: true, gpu: { enabled: true, intervalSec: 5, idleUtil: 5, idleMemoryMiB: 512, stableSamples: 2 }, tunnels: [] };
    let stateCallback;
    const send = () => stateCallback?.(JSON.parse(JSON.stringify(state)));
    state.slurm.jobs = ownJobs;
    const logReads = [];
    window.__slurmUi = { state, send, ownJobs, allJobs, logReads };
    window.lion = {
      initialTheme: { preference: 'light', resolved: 'light' },
      getInitial: async () => ({ profiles: [profile], states: [JSON.parse(JSON.stringify(state))], version: '1.5.0' }),
      setTheme: async preference => ({ preference, resolved: preference === 'system' ? 'light' : preference }),
      onState: callback => { stateCallback = callback; return () => {}; },
      onHostKey: () => () => {}, onTheme: () => () => {}, onShutdown: () => () => {},
      readJobResources: async (_id, jobId) => ({
        jobId,
        name: jobId === '167988' ? 'simulation' : 'train_model',
        user: jobId === '167988' ? 'colleague' : 'user',
        partition: jobId === '167988' ? 'compute' : 'gpu',
        stateCode: jobId === '167988' ? 'R' : 'PD',
        stateLabel: jobId === '167988' ? '运行中' : '排队等待',
        stateTone: jobId === '167988' ? 'positive' : 'pending',
        nodeList: jobId === '167988' ? 'node[01-02]' : '',
        nodes: jobId === '167988' ? 2 : 1,
        gpu: { count: jobId === '167988' ? 2 : 1, label: jobId === '167988' ? 'rtx_4090 × 2' : '1', indices: jobId === '167981' ? [0, 2, 5] : null },
        cpu: { count: 8, numTasks: 1, cpusPerTask: 8, cpusPerTres: 'gpu:8' },
        memory: { total: '64G', minPerNode: '32G', minPerCpu: null, perTres: 'gpu:32768' },
        timeLimit: '1-00:00:00',
        account: 'lab',
        qos: 'normal',
        reqTres: 'cpu=8,mem=64G,node=1,gres/gpu=1',
        allocTres: jobId === '167988' ? 'cpu=8,mem=64G,node=2,gres/gpu=2' : null,
        tresPerNode: 'gres/gpu:1',
        submitTime: '2026-12-23T12:00:00',
      }),
      readJobLog: async (id, jobId, kind, cursor) => {
        logReads.push({ id, jobId, kind, cursor });
        if (window.__slurmUi.failNextLogRead) {
          window.__slurmUi.failNextLogRead = false;
          throw new Error('日志读取失败');
        }
        const delays = window.__slurmUi.logDelays;
        if (delays?.[jobId]) await new Promise(resolve => setTimeout(resolve, delays[jobId]));
        const progress = Array.from({ length: 80 }, (_, index) =>
          `Training progress: 57%|████████▌      | ${39600 + index * 10}/70000 [18:14<18:39, 27.09it/s, Loss=0.0259231]`).join('\r');
        const data = cursor
          ? `${logReads.length === 3 ? '\n' : ''}appended ${logReads.length}\rprogress update\n`
          : kind === 'stderr' ? `${progress}\rstderr initial\r` : `${kind} initial\n`.repeat(160);
        const display = jobId === '167981' ? data : `Job ${jobId} ${kind}\n${data}`;
        const bytes = new TextEncoder().encode(display);
        return { status: 'ready', data: btoa(String.fromCharCode(...bytes)), cursor: { fileId: '1:2', offset: (cursor?.offset ?? 0) + bytes.length }, reset: !cursor, truncated: false, shared: false };
      },
      setSlurmScope: async (_id, scope) => {
        state.slurm.scope = scope; state.slurm.status = 'loading'; state.slurm.jobs = []; delete state.slurm.lastUpdated; delete state.slurm.error; send();
        setTimeout(() => { state.slurm.jobs = scope === 'mine' ? ownJobs : allJobs; state.slurm.status = 'ready'; state.slurm.lastUpdated = Date.now(); send(); }, 650);
      },
      refreshSlurm: async () => {
        const jobs = window.__slurmUi.nextRefreshJobs || state.slurm.jobs;
        delete window.__slurmUi.nextRefreshJobs;
        state.slurm.status = 'loading'; send();
        setTimeout(() => { state.slurm.jobs = jobs; state.slurm.status = 'ready'; state.slurm.error = ''; state.slurm.lastUpdated = Date.now(); send(); }, 650);
      },
    };
  });
}

async function cardMetrics(page) {
  return page.evaluate(() => {
    const card = document.querySelector('[data-testid="slurm-card"]');
    const table = card.querySelector('.slurm-table-wrap');
    const bounds = card.getBoundingClientRect();
    return {
      height: bounds.height, width: bounds.width,
      tableHeight: table?.clientHeight, tableScrollHeight: table?.scrollHeight,
      viewport: innerWidth, document: document.documentElement.scrollWidth,
    };
  });
}

async function measureColumns(table) {
  return table.evaluate(element => {
    const headers = [...element.tHead.rows[0].cells];
    const firstRow = [...element.tBodies[0].rows[0].cells];
    return {
      widths: headers.map(cell => cell.getBoundingClientRect().width),
      numericAlignments: [headers, firstRow].map(row => [5, 6, 9].map(index => getComputedStyle(row[index]).textAlign)),
      elapsedFits: firstRow[5].scrollWidth <= firstRow[5].clientWidth,
    };
  });
}

async function expectCardHeight(page, expected, description) {
  await page.waitForFunction(height => {
    const card = document.querySelector('[data-testid="slurm-card"]');
    return card && Math.abs(card.getBoundingClientRect().height - height) <= 1;
  }, expected);
  const height = Number(await page.getByTestId('slurm-resize-handle').getAttribute('aria-valuenow'));
  assert(Math.abs(height - expected) <= 1, `${description}: accessible height ${height} should match ${expected}`);
}

async function dragCard(page, deltaY) {
  const handle = page.getByTestId('slurm-resize-handle');
  await handle.scrollIntoViewIfNeeded();
  const bounds = await handle.boundingBox();
  assert(bounds, 'resize handle has visible bounds');
  const x = bounds.x + bounds.width / 2;
  const y = bounds.y + bounds.height / 2;
  await page.mouse.move(x, y);
  await page.mouse.down();
  await page.mouse.move(x + 55, y + deltaY, { steps: 12 });
  await page.mouse.up();
}

async function captureRefresh(page) {
  return page.evaluate(() => {
    const card = document.querySelector('[data-testid="slurm-card"]');
    const table = card.querySelector('[data-testid="slurm-table"]');
    const wrap = card.querySelector('.slurm-table-wrap');
    const empty = card.querySelector('[data-testid="slurm-empty"]');
    const pagination = card.querySelector('[data-testid="slurm-pagination"]');
    const rect = element => {
      const { x, y, width, height } = element.getBoundingClientRect();
      return { x, y, width, height };
    };
    const geometry = {
      card: rect(card), footer: rect(card.querySelector('.slurm-footer')),
      content: rect(wrap || empty), scrollTop: wrap?.scrollTop || 0, scrollLeft: wrap?.scrollLeft || 0,
      windowX: scrollX, windowY: scrollY, documentHeight: document.documentElement.scrollHeight,
    };
    window.__slurmRefreshCapture = { table, wrap, empty, pagination, rows: Array.from(table?.querySelectorAll('tbody tr') || []) };
    return { geometry, count: card.querySelector('.count-tag').textContent, page: pagination?.textContent };
  });
}

async function assertRefreshStable(page, before, description) {
  const actual = await page.evaluate(() => {
    const card = document.querySelector('[data-testid="slurm-card"]');
    const table = card.querySelector('[data-testid="slurm-table"]');
    const wrap = card.querySelector('.slurm-table-wrap');
    const empty = card.querySelector('[data-testid="slurm-empty"]');
    const pagination = card.querySelector('[data-testid="slurm-pagination"]');
    const old = window.__slurmRefreshCapture;
    const rows = Array.from(table?.querySelectorAll('tbody tr') || []);
    const rect = element => {
      const { x, y, width, height } = element.getBoundingClientRect();
      return { x, y, width, height };
    };
    return {
      geometry: {
        card: rect(card), footer: rect(card.querySelector('.slurm-footer')),
        content: rect(wrap || empty), scrollTop: wrap?.scrollTop || 0, scrollLeft: wrap?.scrollLeft || 0,
        windowX: scrollX, windowY: scrollY, documentHeight: document.documentElement.scrollHeight,
      },
      count: card.querySelector('.count-tag').textContent, page: pagination?.textContent,
      sameTable: table === old.table && wrap === old.wrap,
      sameRows: rows.length === old.rows.length && rows.every((row, index) => row === old.rows[index]),
      sameEmpty: empty === old.empty, samePagination: pagination === old.pagination,
      loadingPlaceholder: Boolean(card.querySelector('[data-testid="slurm-loading"]')),
    };
  });
  assert(actual.sameTable && actual.sameRows && actual.sameEmpty && actual.samePagination, `${description}: content nodes must be retained`);
  assert.equal(actual.loadingPlaceholder, false, `${description}: known results do not flash a loading placeholder`);
  assert.equal(actual.count, before.count, `${description}: total count stays visible`);
  assert.equal(actual.page, before.page, `${description}: pagination stays visible on its selected page`);
  for (const [key, value] of Object.entries(before.geometry)) {
    if (typeof value === 'number') assert(Math.abs(actual.geometry[key] - value) <= 1, `${description}: ${key} changed from ${value} to ${actual.geometry[key]}`);
    else for (const [axis, coordinate] of Object.entries(value)) assert(Math.abs(actual.geometry[key][axis] - coordinate) <= 1, `${description}: ${key}.${axis} changed from ${coordinate} to ${actual.geometry[key][axis]}`);
  }
  return { retainedNodes: true, geometry: actual.geometry, count: actual.count, page: actual.page };
}

async function measureJobRows(page) {
  return page.getByTestId('slurm-table').evaluate(table => ({
    headerHeight: table.querySelector('thead').getBoundingClientRect().height,
    columnWidths: Array.from(table.querySelectorAll('thead th'), cell => cell.getBoundingClientRect().width),
    rows: Array.from(table.querySelectorAll('tbody tr'), row => ({
      id: row.querySelector('td').textContent,
      partition: row.querySelector('td:nth-child(2)').textContent,
      height: row.getBoundingClientRect().height,
    })),
  }));
}

async function verifyDenseQueueEnd(page, description) {
  const end = await page.getByTestId('slurm-table').evaluate(table => ({
    rows: table.querySelectorAll('tbody tr').length,
    tailHeight: table.getBoundingClientRect().bottom - table.querySelector('tbody tr:last-child').getBoundingClientRect().bottom,
    fillerHeight: table.querySelector('tfoot')?.getBoundingClientRect().height || 0,
  }));
  assert.equal(end.rows, 100, `${description}: full pages contain 100 real jobs`);
  assert(end.tailHeight <= 1 && end.fillerHeight <= 1, `${description}: dense queues must not append empty scrolling space: ${JSON.stringify(end)}`);
  return end;
}

async function verifySparseGrid(page, expectedRows, description, baseline) {
  await page.waitForFunction(count => document.querySelectorAll('[data-testid="slurm-table"] tbody tr').length === count, expectedRows);
  // Vue updates the rows before ResizeObserver sizes the filler. Allow a full
  // rendering cycle between seeing the new row count and reading geometry.
  await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  const layout = await page.evaluate(() => {
    const card = document.querySelector('[data-testid="slurm-card"]');
    const wrap = card.querySelector('.slurm-table-wrap');
    const table = wrap.querySelector('table');
    const wrapBounds = wrap.getBoundingClientRect();
    const tableBounds = table.getBoundingClientRect();
    const rows = Array.from(table.querySelectorAll('tbody tr'));
    const rowHeights = rows.map(row => row.getBoundingClientRect().height);
    const first = rows[0].querySelector('td').getBoundingClientRect();
    const last = rows[0].querySelector('td:last-child').getBoundingClientRect();
    const filler = table.querySelector('tfoot.slurm-grid-fill');
    const fillerCells = Array.from(filler?.querySelectorAll('td') || []);
    const headers = Array.from(table.querySelectorAll('thead th'));
    return {
      cardHeight: card.getBoundingClientRect().height,
      contentHeight: wrap.clientHeight, headerHeight: table.querySelector('thead').getBoundingClientRect().height,
      rowHeights, bottomGap: wrapBounds.top + wrap.clientHeight - tableBounds.bottom,
      blankHeight: wrap.clientHeight - table.querySelector('thead').getBoundingClientRect().height - rowHeights.reduce((sum, height) => sum + height, 0),
      scrollHeight: wrap.scrollHeight, scrollWidth: wrap.scrollWidth, contentWidth: wrap.clientWidth,
      firstColumnX: first.left - wrapBounds.left, actionRight: wrapBounds.left + wrap.clientWidth - last.right,
      filler: filler && {
        hidden: filler.getAttribute('aria-hidden'), height: filler.getBoundingClientRect().height,
        text: filler.textContent.trim(), interactive: filler.querySelectorAll('button, a, input, select, [role="button"]').length,
        cells: fillerCells.map((cell, index) => {
          const bounds = cell.getBoundingClientRect();
          const header = headers[index].getBoundingClientRect();
          const style = getComputedStyle(cell);
          return { left: bounds.left, width: bounds.width, headerLeft: header.left, headerWidth: header.width, background: style.backgroundImage, backgroundColor: style.backgroundColor, leftBorder: parseFloat(style.borderLeftWidth), rightBorder: parseFloat(style.borderRightWidth) };
        }),
      },
      viewport: innerWidth, document: document.documentElement.scrollWidth,
    };
  });
  assert.equal(layout.cardHeight, 760, `${description}: saved drag height remains intact`);
  assert(Math.abs(layout.bottomGap) <= 2, `${description}: table grid should reach the content bottom: ${JSON.stringify(layout)}`);
  const natural = await measureJobRows(page);
  assert(Math.abs(natural.headerHeight - baseline.headerHeight) <= 1, `${description}: column header height stays unchanged`);
  assert.equal(natural.rows.length, baseline.rows.length, `${description}: decorative blank space does not add jobs`);
  for (let index = 0; index < natural.rows.length; index++) {
    assert.equal(natural.rows[index].id, baseline.rows[index].id, `${description}: original job order stays intact`);
    assert(Math.abs(natural.rows[index].height - baseline.rows[index].height) <= 1, `${description}: job ${natural.rows[index].id} keeps natural height ${baseline.rows[index].height}, got ${natural.rows[index].height}`);
  }
  for (let index = 0; index < natural.columnWidths.length; index++) assert(Math.abs(natural.columnWidths[index] - baseline.columnWidths[index]) <= 1, `${description}: column ${index + 1} width stays unchanged`);
  assert(layout.blankHeight > 200, `${description}: extra height remains below the real jobs`);
  assert.equal(await page.getByTestId('slurm-card').locator('.count-tag').textContent(), String(expectedRows), `${description}: only real jobs contribute to the count`);
  assert(layout.filler, `${description}: blank grid exists under the real jobs`);
  assert.equal(layout.filler.hidden, 'true', `${description}: decorative grid is hidden from assistive technology`);
  assert.equal(layout.filler.text, '', `${description}: blank grid does not contain fake job data`);
  assert.equal(layout.filler.interactive, 0, `${description}: blank grid does not add actions`);
  assert.equal(layout.filler.cells.length, 11, `${description}: blank grid follows all original columns`);
  assert(Math.abs(layout.filler.height - layout.blankHeight) <= 2, `${description}: decorative grid covers the unused height`);
  for (const [index, cell] of layout.filler.cells.entries()) {
    assert(Math.abs(cell.left - cell.headerLeft) <= 1 && Math.abs(cell.width - cell.headerWidth) <= 1, `${description}: blank grid column ${index + 1} aligns with its header`);
    assert(cell.background.includes('linear-gradient'), `${description}: blank grid column ${index + 1} has visible horizontal dividers`);
  }
  assert(layout.filler.cells[0].rightBorder >= 1 && layout.filler.cells[10].leftBorder >= 1, `${description}: vertical sticky-column borders extend through blank space`);
  assert.equal(layout.filler.cells[9].leftBorder, 0, `${description}: priority stays in the scrollable job data`);
  for (const index of [0, 10]) assert(!['rgba(0, 0, 0, 0)', 'transparent'].includes(layout.filler.cells[index].backgroundColor), `${description}: pinned blank column ${index + 1} has an opaque surface`);
  assert(layout.scrollHeight <= layout.contentHeight + 1, `${description}: sparse rows do not introduce vertical scrolling`);
  assert(layout.document <= layout.viewport + 1, `${description}: horizontal overflow stays inside the card`);
  if (layout.scrollWidth > layout.contentWidth) {
    const sticky = await page.locator('.slurm-table-wrap').evaluate(element => {
      const bounds = element.getBoundingClientRect();
      const row = element.querySelector('tbody tr');
      const priority = row.querySelector('.slurm-priority');
      element.scrollLeft = 0;
      const priorityBefore = priority.getBoundingClientRect().left;
      element.scrollLeft = element.scrollWidth;
      return {
        scrollLeft: element.scrollLeft,
        priorityMovement: priorityBefore - priority.getBoundingClientRect().left,
        firstColumnX: row.querySelector('td').getBoundingClientRect().left - bounds.left,
        actionRight: bounds.left + element.clientWidth - row.querySelector('td:last-child').getBoundingClientRect().right,
        fillerColumns: Array.from(element.querySelectorAll('tfoot td'), (cell, index) => {
          const cellBounds = cell.getBoundingClientRect();
          const headerBounds = element.querySelectorAll('thead th')[index].getBoundingClientRect();
          return { left: cellBounds.left, headerLeft: headerBounds.left, width: cellBounds.width, headerWidth: headerBounds.width };
        }),
      };
    });
    assert(sticky.scrollLeft > 0 && Math.abs(sticky.firstColumnX) <= 1 && Math.abs(sticky.actionRight) <= 1, `${description}: outer columns stay visible after horizontal scrolling: ${JSON.stringify(sticky)}`);
    assert(Math.abs(sticky.priorityMovement - sticky.scrollLeft) <= 1, `${description}: priority scrolls with the other job data`);
    for (const [index, cell] of sticky.fillerColumns.entries()) assert(Math.abs(cell.left - cell.headerLeft) <= 1 && Math.abs(cell.width - cell.headerWidth) <= 1, `${description}: blank grid column ${index + 1} stays aligned after scrolling`);
  }
  return layout;
}

async function verifyResize(page, sparseBaselines) {
  await page.setViewportSize({ width: 1366, height: 1500 });
  const card = page.getByTestId('slurm-card');
  const handle = page.getByTestId('slurm-resize-handle');
  assert.equal(await handle.getAttribute('role'), 'separator');
  assert.equal(await handle.getAttribute('aria-orientation'), 'horizontal');
  assert.equal(await handle.getAttribute('aria-valuemin'), '280');
  assert.equal(await handle.getAttribute('aria-valuemax'), '2400');
  assert.equal(await page.evaluate(key => localStorage.getItem(key), resizeStorageKey), null, 'untouched cards keep automatic height');
  const initial = await cardMetrics(page);
  assert(initial.tableScrollHeight > initial.tableHeight, 'large queues start with vertical scrolling');
  await page.evaluate(() => window.scrollTo(0, 0));
  const initialGrip = await handle.boundingBox();
  await page.setViewportSize({ width: 1366, height: Math.ceil(initialGrip.y + initialGrip.height / 2 + 20) });
  const edgeGrip = await handle.boundingBox();
  const edgeX = edgeGrip.x + edgeGrip.width / 2;
  const edgeY = edgeGrip.y + edgeGrip.height / 2;
  assert(await page.evaluate(y => innerHeight - y <= 40, edgeY), 'stationary press starts near the lower viewport edge');
  await page.mouse.move(edgeX, edgeY);
  await page.mouse.down();
  await page.waitForTimeout(180);
  assert.equal((await cardMetrics(page)).height, initial.height, 'holding the grip still must not begin edge scrolling or resize');
  assert.equal(await page.evaluate(key => localStorage.getItem(key), resizeStorageKey), null, 'holding the grip still keeps automatic height unsaved');
  await page.mouse.up();
  assert.equal(await page.evaluate(() => document.documentElement.classList.contains('resizing-card')), false);
  assert.equal(await page.evaluate(key => localStorage.getItem(key), resizeStorageKey), null, 'clicking the grip keeps automatic height unsaved');

  await page.mouse.down();
  await page.mouse.move(edgeX, (await page.viewportSize()).height - 2, { steps: 3 });
  await page.waitForFunction(() => window.scrollY > 30 && Number(document.querySelector('[data-testid="slurm-resize-handle"]').getAttribute('aria-valuenow')) === 2400);
  await expectCardHeight(page, 2400, 'actual edge dragging auto-scrolls to the maximum');
  const edgeScroll = await page.evaluate(() => window.scrollY);
  await page.waitForTimeout(80);
  assert.equal(await page.evaluate(() => window.scrollY), edgeScroll, 'edge scrolling stops at maximum height');
  await page.mouse.up();
  assert.equal(await page.evaluate(() => document.documentElement.classList.contains('resizing-card')), false);
  await handle.dblclick();
  await page.setViewportSize({ width: 1366, height: 1500 });
  await page.evaluate(() => window.scrollTo(0, 0));
  await dragCard(page, 220);
  const enlarged = await cardMetrics(page);
  assert(Math.abs(enlarged.height - initial.height - 220) <= 1, 'dragging downward grows the whole card by the pointer distance');
  assert(enlarged.tableHeight >= initial.tableHeight + 219, 'a larger card exposes more table rows');
  assert(Math.abs(enlarged.width - initial.width) <= 1, 'vertical resizing preserves card width');
  await dragCard(page, -100);
  const smaller = await cardMetrics(page);
  assert(Math.abs(smaller.height - enlarged.height + 100) <= 1, 'dragging upward shrinks the card');
  await handle.evaluate(element => element.addEventListener('pointerdown', event => { window.__slurmPointerId = event.pointerId; }, { once: true }));
  await handle.scrollIntoViewIfNeeded();
  const cancelGrip = await handle.boundingBox();
  const cancelX = cancelGrip.x + cancelGrip.width / 2;
  const cancelY = cancelGrip.y + cancelGrip.height / 2;
  await page.mouse.move(cancelX, cancelY);
  await page.mouse.down();
  await page.mouse.move(cancelX, cancelY + 16, { steps: 3 });
  await handle.dispatchEvent('pointercancel', { pointerId: await page.evaluate(() => window.__slurmPointerId), isPrimary: true });
  assert.equal(await page.evaluate(() => document.documentElement.classList.contains('resizing-card')), false, 'pointer cancellation removes the drag cursor and selection lock');
  const cancelledHeight = (await cardMetrics(page)).height;
  await page.mouse.move(cancelX, cancelY + 50);
  await page.mouse.up();
  await page.waitForTimeout(80);
  assert.equal((await cardMetrics(page)).height, cancelledHeight, 'cancelled pointer movement no longer resizes the card');
  const chosenHeight = Number(await handle.getAttribute('aria-valuenow'));
  assert.equal(Number(await page.evaluate(key => localStorage.getItem(key), resizeStorageKey)), chosenHeight, 'drag release saves the chosen height');

  await page.getByTestId('slurm-refresh').scrollIntoViewIfNeeded();
  const beforeRefresh = await captureRefresh(page);
  await page.getByTestId('slurm-refresh').click();
  await page.waitForFunction(() => document.querySelector('[data-testid="slurm-card"]').getAttribute('aria-busy') === 'true');
  await assertRefreshStable(page, beforeRefresh, 'resized manual refresh');
  await expectCardHeight(page, chosenHeight, 'loading preserves height');
  await page.waitForFunction(() => document.querySelector('[data-testid="slurm-card"]').getAttribute('aria-busy') === 'false');
  await expectCardHeight(page, chosenHeight, 'refresh preserves height');
  await page.getByTestId('slurm-scope-all').click();
  await page.waitForFunction(() => document.querySelectorAll('[data-testid="slurm-table"] tbody tr').length === 4);
  await expectCardHeight(page, chosenHeight, 'all scope preserves height with fewer rows');
  await page.getByTestId('slurm-scope-mine').click();
  await page.waitForFunction(() => document.querySelectorAll('[data-testid="slurm-table"] tbody tr').length === 3);
  await expectCardHeight(page, chosenHeight, 'personal scope preserves height');
  await page.evaluate(() => { const { state, send } = window.__slurmUi; state.slurm.availability = 'unavailable'; send(); });
  await card.waitFor({ state: 'hidden' });
  await page.evaluate(() => { const { state, send, largeJobs } = window.__slurmUi; state.slurm.availability = 'available'; state.slurm.jobs = largeJobs; send(); });
  await card.waitFor();
  await expectCardHeight(page, chosenHeight, 'remount preserves height');

  await handle.focus();
  await handle.press('ArrowDown');
  await expectCardHeight(page, chosenHeight + 24, 'keyboard expands');
  await handle.press('Shift+ArrowUp');
  await expectCardHeight(page, chosenHeight + 24 - 80, 'shift keyboard shrinks');
  await handle.press('Home');
  await expectCardHeight(page, 280, 'minimum keyboard height');
  await page.setViewportSize({ width: 800, height: 1000 });
  await page.evaluate(() => { const { state, send } = window.__slurmUi; state.slurm.status = 'error'; state.slurm.error = Array(60).fill('Slurm 控制器暂时无法连接，请检查集群状态并等待自动重试。').join('\n'); send(); });
  await card.locator('.slurm-warning').waitFor();
  await handle.scrollIntoViewIfNeeded();
  const measureWarning = () => page.evaluate(() => {
    const card = document.querySelector('[data-testid="slurm-card"]');
    const warning = card.querySelector('.slurm-warning');
    const footer = card.querySelector('.slurm-footer');
    const grip = card.querySelector('[data-testid="slurm-resize-handle"]');
    const bounds = card.getBoundingClientRect();
    const footerBounds = footer.getBoundingClientRect();
    const gripBounds = grip.getBoundingClientRect();
    const atGrip = document.elementFromPoint(gripBounds.x + gripBounds.width / 2, gripBounds.y + gripBounds.height / 2);
    return { warningHeight: warning.clientHeight, warningScrollHeight: warning.scrollHeight, footerInside: footerBounds.top >= bounds.top && footerBounds.bottom <= gripBounds.top + 1, gripInside: gripBounds.bottom <= bounds.bottom + 1, gripReachable: atGrip === grip || grip.contains(atGrip), viewport: innerWidth, document: document.documentElement.scrollWidth };
  });
  const warningLayout = await measureWarning();
  assert(warningLayout.warningHeight <= 71 && warningLayout.warningScrollHeight > warningLayout.warningHeight, `long warnings scroll within minimum cards: ${JSON.stringify(warningLayout)}`);
  assert(warningLayout.footerInside && warningLayout.gripInside && warningLayout.gripReachable, `warning must leave footer and resize grip reachable: ${JSON.stringify(warningLayout)}`);
  await page.evaluate(() => { const { state, send } = window.__slurmUi; state.slurm.status = 'loading'; send(); });
  await page.waitForFunction(() => document.querySelector('[data-testid="slurm-card"]').getAttribute('aria-busy') === 'true');
  assert.equal(await page.getByTestId('slurm-loading').count(), 0, 'refresh with a warning retains the previous table');
  assert.equal(await card.locator('tbody tr').count(), 100);
  const loadingWarningLayout = await measureWarning();
  assert(loadingWarningLayout.footerInside && loadingWarningLayout.gripInside && loadingWarningLayout.gripReachable, `loading and warning must leave footer and grip reachable at800px: ${JSON.stringify(loadingWarningLayout)}`);
  assert(loadingWarningLayout.document <= loadingWarningLayout.viewport + 1, `loading warning causes outer overflow: ${JSON.stringify(loadingWarningLayout)}`);
  await card.screenshot({ path: path.join(output, 'slurm-card-min-warning.png') });
  await page.evaluate(() => { const { state, send, largeJobs } = window.__slurmUi; state.slurm.status = 'ready'; state.slurm.error = ''; state.slurm.jobs = largeJobs; send(); });
  await card.locator('.slurm-warning').waitFor({ state: 'hidden' });
  await page.setViewportSize({ width: 1366, height: 1500 });
  await handle.press('ArrowUp');
  await expectCardHeight(page, 280, 'minimum clamps further shrinking');
  await handle.press('End');
  await expectCardHeight(page, 2400, 'maximum keyboard height');
  await handle.press('ArrowDown');
  await expectCardHeight(page, 2400, 'maximum clamps further growing');
  await handle.press('Home');
  await handle.dblclick();
  assert.equal(await page.evaluate(key => localStorage.getItem(key), resizeStorageKey), null, 'double click restores automatic height');
  const reset = await cardMetrics(page);
  assert(reset.tableHeight <= 340, 'reset restores the default table height');
  await handle.focus();
  await handle.press('Home');
  for (let index = 0; index < 6; index++) await handle.press('Shift+ArrowDown');
  await expectCardHeight(page, 760, 'chosen restart height');
  await page.setViewportSize({ width: 880, height: 1000 });
  const narrow = await cardMetrics(page);
  assert(narrow.document <= narrow.viewport + 1, `resized page overflow: ${JSON.stringify(narrow)}`);
  await expectCardHeight(page, 760, 'window width changes preserve height');
  const denseQueueEnd = await verifyDenseQueueEnd(page, 'enlarged dense queue');
  await page.evaluate(() => { const { state, send, ownJobs } = window.__slurmUi; state.slurm.jobs = ownJobs; send(); });
  const sparseThree = await verifySparseGrid(page, 3, 'enlarged personal queue', sparseBaselines.mine);
  await page.getByTestId('slurm-scope-all').click();
  const sparseFour = await verifySparseGrid(page, 4, 'enlarged all-users queue', sparseBaselines.all);
  await card.screenshot({ path: path.join(output, 'slurm-card-sparse-grid.png') });
  await page.reload();
  await card.waitFor();
  await expectCardHeight(page, 760, 'reload restores saved height');
  const sparseReload = await verifySparseGrid(page, 3, 'saved height after reload', sparseBaselines.mine);
  await card.screenshot({ path: path.join(output, 'slurm-card-resized.png') });
  return { initialHeight: initial.height, enlargedHeight: enlarged.height, smallerHeight: smaller.height, savedHeight: 760, stationaryPress: true, edgeAutoScroll: { clampedAt: 2400, scrollY: edgeScroll }, pointerCancel: true, warningLayout, loadingWarningLayout, refreshStable: true, scopeStable: true, remountStable: true, keyboard: true, reset: true, reload: true, narrow, denseQueueEnd, sparseThree, sparseFour, sparseReload };
}

async function verifyPersistentRestart(errors) {
  const profileDirectory = await fs.mkdtemp(path.join(output, 'slurm-resize-profile-'));
  const options = { ...chromeOptions, locale: 'zh-CN', viewport: { width: 1366, height: 1500 }, colorScheme: 'light' };
  let context;
  try {
    context = await chromium.launchPersistentContext(profileDirectory, options);
    const firstPage = await context.newPage();
    firstPage.on('pageerror', error => errors.push(error.message));
    await installMockApi(firstPage);
    await firstPage.goto(fixtureUrl);
    const handle = firstPage.getByTestId('slurm-resize-handle');
    await handle.waitFor();
    const sparseBaseline = await measureJobRows(firstPage);
    await handle.focus();
    await handle.press('Home');
    for (let index = 0; index < 6; index++) await handle.press('Shift+ArrowDown');
    await expectCardHeight(firstPage, 760, 'saved before browser exit');
    assert.equal(await firstPage.evaluate(key => localStorage.getItem(key), resizeStorageKey), '760');
    await firstPage.getByTestId('job-log-167981').click();
    const firstDialog = firstPage.getByTestId('slurm-log-dialog');
    assert.equal(await firstDialog.getByRole('checkbox').isChecked(), false);
    await firstDialog.getByRole('button', { name: '.err' }).click();
    await firstDialog.getByText(/stderr initial/).waitFor();
    await firstPage.evaluate(() => { window.__slurmUi.failNextLogRead = true; });
    await firstDialog.getByRole('checkbox').click();
    await firstDialog.getByRole('alert').waitFor();
    assert.match(await firstDialog.getByRole('alert').textContent(), /日志读取失败/);
    assert.equal(await firstDialog.getByRole('checkbox').isChecked(), false, 'an error pauses the current dialog');
    await context.close();
    context = undefined;

    context = await chromium.launchPersistentContext(profileDirectory, options);
    const reopenedPage = await context.newPage();
    reopenedPage.on('pageerror', error => errors.push(error.message));
    await installMockApi(reopenedPage);
    await reopenedPage.goto(fixtureUrl);
    await reopenedPage.getByTestId('slurm-card').waitFor();
    await expectCardHeight(reopenedPage, 760, 'fresh browser process restores saved height');
    assert.equal(await reopenedPage.evaluate(key => localStorage.getItem(key), resizeStorageKey), '760');
    await verifySparseGrid(reopenedPage, 3, 'saved height after full browser restart', sparseBaseline);
    await reopenedPage.getByTestId('slurm-card').screenshot({ path: path.join(output, 'slurm-card-restarted.png') });
    await reopenedPage.getByTestId('job-log-167981').click();
    const reopenedDialog = reopenedPage.getByTestId('slurm-log-dialog');
    assert.equal(await reopenedDialog.getByRole('button', { name: '.err' }).getAttribute('aria-pressed'), 'true');
    assert.equal(await reopenedDialog.getByRole('checkbox').isChecked(), true, 'restart restores the last user choice after a read error');
    await reopenedPage.waitForFunction(() => window.__slurmUi.logReads.some(read => read.cursor && read.kind === 'stderr'));
    assert(await reopenedPage.evaluate(() => window.__slurmUi.logReads.every(read => read.kind === 'stderr')));
    return { passed: true, restoredHeight: 760, logPreferences: { stream: 'stderr', follow: true }, isolatedBrowserProcess: true };
  } finally {
    await context?.close();
    assert.equal(path.dirname(profileDirectory), output, 'temporary browser profile stays inside test-output');
    assert(path.basename(profileDirectory).startsWith('slurm-resize-profile-'));
    await fs.rm(profileDirectory, { recursive: true, force: true });
  }
}

async function verifyWebKitGrid() {
  const browser = await require('playwright').webkit.launch({ headless: true });
  try {
    const page = await browser.newPage({ locale: 'zh-CN', viewport: { width: 1366, height: 1600 } });
    await page.route('https://lion.test/**', route => {
      const file = new URL(route.request().url()).pathname.slice(1) || 'index.html';
      return route.fulfill({ path: path.join(root, 'dist', file) });
    });
    await installMockApi(page);
    await page.goto('https://lion.test/');
    const card = page.getByTestId('slurm-card');
    await card.waitFor();
    const baseline = await measureJobRows(page);
    await dragCard(page, 280);
    await page.waitForFunction(() => document.querySelector('.slurm-grid-fill')?.offsetHeight > 270);
    const afterDrag = await measureJobRows(page);
    assert.deepEqual(afterDrag.rows, baseline.rows, 'Dragging must preserve natural job heights');
    const grip = page.getByTestId('slurm-resize-handle');
    await grip.press('Home');
    for (let i = 0; i < 6; i++) await grip.press('Shift+ArrowDown');
    await page.waitForFunction(() => document.querySelector('.slurm-grid-fill')?.offsetHeight > 350);
    await verifySparseGrid(page, 3, 'WebKit enlarged queue', baseline);
    await page.evaluate(() => {
      const { state, send, ownJobs } = window.__slurmUi;
      state.slurm.jobs = Array.from({ length: 100 }, (_, i) => ({ ...ownJobs[0], id: String(7000 + i) }));
      send();
    });
    await page.waitForFunction(() => document.querySelector('.slurm-grid-fill')?.offsetHeight === 0);
    await verifyDenseQueueEnd(page, 'WebKit dense queue');
    console.log('WebKit Slurm resize, natural rows and dense queue passed.');
  } finally { await browser.close(); }
}

(async () => {
  await fs.mkdir(output, { recursive: true });
  if (process.argv.includes('--webkit-grid')) return verifyWebKitGrid();
  const browser = await chromium.launch(chromeOptions);
  const errors = [];
  try {
    const page = await browser.newPage({ locale: 'zh-CN', viewport: { width: 1366, height: 1000 }, colorScheme: 'light' });
    page.on('pageerror', error => errors.push(error.message));
    await installMockApi(page);
    await page.goto(fixtureUrl);
    const card = page.getByTestId('slurm-card');
    await card.waitFor();
    const table = page.getByTestId('slurm-table');
    const headers = table.locator('th');
    assert.deepEqual(await headers.allTextContents(), ['作业编号', '分区', '作业名称', '用户', '状态', '已运行时间', 'GPU 编号', '节点列表', '原因', '权重', '日志资源删除']);
    assert.deepEqual(await headers.last().locator('span').allTextContents(), ['日志', '资源', '删除']);
    assert.equal(await card.locator('tbody tr').count(), 3);
    assert.deepEqual(await card.locator('td.slurm-gpu-indices').allTextContents(), ['0, 2, 5', '—', '—']);
    const compactColumns = await measureColumns(table);
    assert.deepEqual(compactColumns.widths.map(Math.round), [108, 80, 164, 100, 96, 120, 92, 116, 152, 80, 156]);
    assert.deepEqual(compactColumns.numericAlignments, [['center', 'center', 'right'], ['center', 'center', 'right']]);
    assert(compactColumns.elapsedFits, 'multi-day elapsed time fits at the minimum table width');
    const longName = card.locator('.slurm-job-name').nth(1);
    assert.equal(await longName.textContent(), 'very_long_training_experiment_name_for_array_jobs');
    assert(await longName.evaluate(name => {
      const range = document.createRange();
      range.selectNodeContents(name);
      const bounds = name.getBoundingClientRect();
      const lines = [...range.getClientRects()];
      return lines.length > 1 && lines.every(line => line.right <= bounds.right + 1);
    }), 'long Slurm job name wraps within its column');
    assert.equal(await card.getByText('运行中', { exact: true }).count(), 1);
    assert.equal(await card.getByText('等待可用资源', { exact: true }).count(), 1);
    assert.equal(await card.getByText('达到服务质量规定的用户通用资源上限', { exact: true }).count(), 1);
    assert.equal(await card.locator('tbody tr').nth(1).locator('td').nth(7).textContent(), '—');
    assert.equal(await card.getByText('等待可用资源', { exact: true }).getAttribute('title'), 'Slurm 原因：Resources');
    const sparseBaselines = { mine: await measureJobRows(page) };
    await page.getByTestId('slurm-refresh').scrollIntoViewIfNeeded();
    await page.evaluate(() => { window.__slurmUi.nextRefreshJobs = window.__slurmUi.ownJobs.map((job, index) => index ? job : { ...job, elapsed: '2-03:11:35' }); });
    const beforeManual = await captureRefresh(page);
    await page.getByTestId('slurm-refresh').click();
    await page.waitForFunction(() => document.querySelector('[data-testid="slurm-card"]').getAttribute('aria-busy') === 'true');
    const manualRefresh = await assertRefreshStable(page, beforeManual, 'automatic-height manual refresh while loading');
    await page.waitForFunction(() => document.querySelector('[data-testid="slurm-card"]').getAttribute('aria-busy') === 'false');
    await assertRefreshStable(page, beforeManual, 'automatic-height manual refresh after completion');
    assert.equal(await card.locator('tbody tr').first().locator('td').nth(5).textContent(), '2-03:11:35', 'fresh values update the retained row');
    const beforeScopeLoading = await cardMetrics(page);
    await page.getByTestId('slurm-scope-all').click();
    await page.getByTestId('slurm-loading').waitFor();
    assert.equal(await page.getByTestId('slurm-table').count(), 0, 'old-scope rows must disappear while switching');
    assert(Math.abs((await cardMetrics(page)).height - beforeScopeLoading.height) <= 1, 'uncached scope loading preserves card height');
    assert.equal(await page.getByTestId('slurm-scope-all').getAttribute('aria-pressed'), 'true');
    await page.waitForFunction(() => document.querySelectorAll('[data-testid="slurm-table"] tbody tr').length === 4);
    await page.evaluate(() => {
      const { state, send } = window.__slurmUi;
      state.slurm.jobs = state.slurm.jobs.map(job => job.id === '167988' ? { ...job, stateCode: 'R' } : job);
      send();
    });
    const logButton = page.getByTestId('job-log-167981');
    assert.equal(await logButton.count(), 1);
    assert.equal(await logButton.textContent(), '');
    assert.equal(await logButton.locator('svg').count(), 1);
    assert.equal(await page.getByTestId('job-log-167987').count(), 0, 'pending jobs have no log button');
    assert.equal(await page.getByTestId('job-log-167988').count(), 0, 'running jobs owned by other users have no log button');
    assert.equal(await logButton.evaluate(button => button.nextElementSibling?.dataset.testid), 'job-resources-167981');
    assert.equal(await page.getByTestId('job-resources-167981').evaluate(button => button.nextElementSibling?.dataset.testid), 'job-cancel-167981');
    assert.equal(await page.getByTestId('job-resources-167987').count(), 1, 'pending own jobs have a resources button');
    assert.equal(await page.getByTestId('job-resources-167988').count(), 1, 'other users jobs also have a resources button');
    const center = async locator => {
      const { x, width } = await locator.boundingBox();
      return x + width / 2;
    };
    assert(Math.abs(await center(headers.last().getByText('日志')) - await center(logButton)) < 1);
    assert(Math.abs(await center(headers.last().getByText('资源')) - await center(page.getByTestId('job-resources-167981'))) < 1);
    assert(Math.abs(await center(headers.last().getByText('删除')) - await center(page.getByTestId('job-cancel-167987'))) < 1);
    // Open resources dialog for another user's job
    await page.getByTestId('job-resources-167988').click();
    const resDialog = page.getByTestId('slurm-resource-dialog');
    await resDialog.waitFor({ state: 'visible' });
    assert.equal((await resDialog.getByTestId('slurm-res-gpu').textContent()).trim(), 'rtx_4090 × 2');
    assert.equal((await resDialog.getByTestId('slurm-res-cpu').textContent()).trim(), '8');
    assert.equal((await resDialog.getByTestId('slurm-res-mem').textContent()).trim(), '64G');
    assert.equal((await resDialog.getByTestId('slurm-res-nodes').textContent()).trim(), '2');
    await page.keyboard.press('Escape');
    await resDialog.waitFor({ state: 'hidden' });
    await logButton.click();
    const logDialog = page.getByTestId('slurm-log-dialog');
    const logContent = logDialog.locator('.slurm-log-view');
    assert.equal(await logDialog.getByRole('heading').textContent(), '作业');
    assert.equal(await logDialog.getByText('仅显示最近的日志内容').count(), 0);
    assert.equal(await logDialog.getByTestId('slurm-log-job-167981').getAttribute('aria-pressed'), 'true');
    assert.equal(await logDialog.locator('.slurm-log-jobs button').count(), 1);
    await logDialog.getByText(/stdout initial/).waitFor();
    await logDialog.getByRole('button', { name: '.err' }).click();
    await logDialog.getByText(/stderr initial/).waitFor();
    assert.equal(await logDialog.getByText(/stdout initial/).count(), 0);
    const logText = logDialog.locator('.slurm-log-text');
    const rendered = await logText.textContent();
    assert.equal(rendered.includes('\r'), false);
    assert(rendered.startsWith('Training progress: 57%|████████▌'));
    assert.equal(rendered.split('\n').length, 82, 'each carriage-return progress update appears on its own line');
    assert(await logDialog.evaluate(dialog => dialog.clientWidth >= innerWidth * 0.9), 'dialog uses most of the app width');
    assert.equal(await logText.evaluate(text => getComputedStyle(text).whiteSpace), 'pre');
    await logDialog.getByRole('checkbox').check();
    await page.waitForFunction(() => window.__slurmUi.logReads.length >= 4);
    await page.waitForFunction(() => document.querySelector('.slurm-log-text')?.textContent.includes('appended 4'));
    assert((await logText.textContent()).includes('stderr initial\nappended 3\nprogress update'), 'split CRLF still appears as one line break');
    assert.equal(await logContent.evaluate(view => Math.abs(view.scrollHeight - view.clientHeight - view.scrollTop) < 2), true);
    assert.equal(await page.evaluate(() => window.__slurmUi.logReads.at(-1).cursor.fileId), '1:2');
    await logDialog.getByRole('checkbox').uncheck();
    const stoppedReads = await page.evaluate(() => window.__slurmUi.logReads.length);
    await page.waitForTimeout(1100);
    assert.equal(await page.evaluate(() => window.__slurmUi.logReads.length), stoppedReads);
    await logDialog.getByRole('checkbox').check();
    await page.keyboard.press('Escape');
    await logDialog.waitFor({ state: 'hidden' });
    assert.equal(await logButton.evaluate(button => document.activeElement === button), true);
    const closedReads = await page.evaluate(() => window.__slurmUi.logReads.length);
    await page.waitForTimeout(1100);
    assert.equal(await page.evaluate(() => window.__slurmUi.logReads.length), closedReads);
    await page.getByTestId('open-settings').click();
    await page.getByTestId('settings-tab-appearance').click();
    await page.getByTestId('theme-dark').click();
    await page.getByTestId('settings-close').click();
    await page.waitForFunction(() => document.documentElement.dataset.theme === 'dark');
    await page.setViewportSize({ width: 1920, height: 1080 });
    const wideColumns = await measureColumns(table);
    const growth = wideColumns.widths.map((width, index) => Math.round(width - compactColumns.widths[index]));
    assert.deepEqual([growth[5], growth[6], growth[9]], [0, 0, 0], 'numeric columns keep their widths');
    assert(growth[2] > growth[8] && growth[8] > growth[7] && growth[7] > 0, 'extra space prioritizes job name, reason and node list');
    await logButton.click();
    assert.equal(await logDialog.getByRole('button', { name: '.err' }).getAttribute('aria-pressed'), 'true');
    assert.equal(await logDialog.getByRole('checkbox').isChecked(), true);
    await logDialog.getByText(/stderr initial/).waitFor();
    assert.equal(await page.evaluate(index => window.__slurmUi.logReads[index].kind, closedReads), 'stderr');
    await logDialog.getByRole('checkbox').uncheck();
    assert(await logDialog.evaluate(dialog => dialog.clientWidth >= innerWidth * 0.9), 'wide dashboards use a wider log dialog');
    await logDialog.screenshot({ path: path.join(output, 'slurm-log-dialog-dark.png') });
    await page.keyboard.press('Escape');
    await logButton.click();
    assert.equal(await logDialog.getByRole('checkbox').isChecked(), false, 'an explicit uncheck is restored');
    await page.evaluate(() => {
      const { state, send } = window.__slurmUi;
      state.slurm.jobs = state.slurm.jobs.map(job => job.id === '167987' ? { ...job, stateCode: 'R' } : job);
      window.__slurmUi.logDelays = { '167981': 580 };
      send();
    });
    const alternate = logDialog.getByTestId('slurm-log-job-167987');
    await alternate.waitFor();
    await logDialog.getByRole('checkbox').check();
    await alternate.click();
    await logContent.getByText(/Job 167987 stderr/).waitFor();
    assert.equal(await alternate.getAttribute('aria-pressed'), 'true');
    assert.equal(await logDialog.getByRole('checkbox').isChecked(), true);
    await page.waitForFunction(() => window.__slurmUi.logReads.some(read => read.jobId === '167987' && read.cursor));
    assert((await logContent.textContent()).startsWith('Job 167987 stderr'), 'a late response for the previous job must not overwrite this job');
    await page.evaluate(() => {
      const { state, send } = window.__slurmUi;
      state.slurm.jobs = state.slurm.jobs.map(job => job.id === '167987' ? { ...job, stateCode: 'PD' } : job);
      send();
    });
    await logDialog.getByText('该作业已不在运行中').waitFor();
    assert.equal(await alternate.count(), 0);
    await logDialog.getByTestId('slurm-log-job-167981').click();
    await logContent.getByText(/stderr initial/).waitFor();
    await logDialog.getByRole('checkbox').uncheck();
    await page.keyboard.press('Escape');
    await page.setViewportSize({ width: 1366, height: 1000 });
    assert.equal(await card.getByText('colleague', { exact: true }).count(), 1);
    sparseBaselines.all = await measureJobRows(page);
    for (const [skin, theme] of ['classic', 'slate'].flatMap(skin => ['light', 'dark'].map(theme => [skin, theme]))) {
      await page.getByTestId('open-settings').click();
      await page.getByTestId('settings-tab-appearance').click();
      await page.getByTestId(`skin-${skin}`).click();
      await page.getByTestId(`theme-${theme}`).click();
      await page.getByTestId('settings-close').click();
      await page.waitForFunction(theme => document.documentElement.dataset.theme === theme, theme);
      await page.waitForTimeout(220);
      const sticky = await table.evaluate(element => {
        const row = element.tBodies[0].rows[0];
        const outer = [row.cells[0], row.cells[row.cells.length - 1]];
        const before = outer.map(cell => getComputedStyle(cell).backgroundColor);
        const wrap = element.parentElement;
        wrap.scrollLeft = 0;
        const positions = outer.map(cell => cell.getBoundingClientRect().x);
        wrap.scrollLeft = 240;
        const fixed = outer.every((cell, index) =>
          getComputedStyle(cell).position === 'sticky' && Math.abs(cell.getBoundingClientRect().x - positions[index]) < 1);
        const scrolled = wrap.scrollLeft;
        wrap.scrollLeft = 0;
        return { before, fixed, scrolled, columns: row.cells.length, minWidth: getComputedStyle(element).minWidth };
      });
      assert.equal(sticky.minWidth, '1264px');
      assert.equal(sticky.columns, 11);
      assert(sticky.fixed && sticky.scrolled > 0);
      assert(sticky.before.every(color => /^rgb\(/.test(color)));
      await logButton.click();
      await logText.waitFor();
      const logLayout = await logDialog.evaluate(dialog => {
        const backdrop = dialog.parentElement;
        const style = getComputedStyle(backdrop);
        const available = backdrop.clientWidth - parseFloat(style.paddingLeft) - parseFloat(style.paddingRight);
        return { fills: Math.abs(dialog.getBoundingClientRect().width - available) < 1, whiteSpace: getComputedStyle(dialog.querySelector('.slurm-log-text')).whiteSpace };
      });
      assert.deepEqual(logLayout, { fills: true, whiteSpace: 'pre' });
      await page.keyboard.press('Escape');
      await logDialog.waitFor({ state: 'hidden' });
      await card.screenshot({ path: path.join(output, `slurm-card-${skin}-${theme}.png`) });
      await page.evaluate(() => window.scrollTo(0, 0));
      await page.screenshot({ path: path.join(output, `slurm-ui-${skin}-${theme}.png`), fullPage: true });
    }
    await page.setViewportSize({ width: 880, height: 1000 });
    const layout = await page.evaluate(() => ({ viewport: innerWidth, document: document.documentElement.scrollWidth, tableWidth: document.querySelector('.slurm-table-wrap').clientWidth, tableScrollWidth: document.querySelector('.slurm-table-wrap').scrollWidth }));
    assert(layout.document <= layout.viewport + 1, `page overflow: ${JSON.stringify(layout)}`);
    assert(layout.tableScrollWidth > layout.tableWidth, 'narrow table should scroll within its card');
    await page.screenshot({ path: path.join(output, 'slurm-ui-narrow.png'), fullPage: true });
    await page.evaluate(() => { const { state, send } = window.__slurmUi; state.status = 'disconnected'; send(); });
    await card.getByText('连接已断开，当前展示上次结果。', { exact: true }).waitFor();
    assert.equal(await page.getByTestId('slurm-refresh').isDisabled(), true);
    assert.equal(await page.getByTestId('slurm-scope-mine').isDisabled(), true);
    assert.equal(await card.locator('tbody tr').count(), 4);
    await page.evaluate(() => { const { state, send } = window.__slurmUi; state.status = 'connected'; state.slurm.status = 'error'; state.slurm.error = '读取作业超时'; send(); });
    await card.getByText('读取作业超时 · 当前展示上次结果', { exact: true }).waitFor();
    assert.equal(await card.locator('tbody tr').count(), 4);
    await page.evaluate(() => { const { state, send } = window.__slurmUi; state.slurm.availability = 'unavailable'; state.slurm.jobs = []; send(); });
    await card.waitFor({ state: 'hidden' });
    await page.evaluate(() => { const { state, send } = window.__slurmUi; state.slurm.availability = 'unknown'; state.slurm.status = 'error'; state.slurm.error = 'Slurm 控制器暂时无法连接'; send(); });
    await page.getByTestId('slurm-detect-note').waitFor();
    await page.evaluate(() => { const { state, send } = window.__slurmUi; state.slurm.availability = 'available'; state.slurm.status = 'ready'; state.slurm.error = ''; state.slurm.jobs = []; send(); });
    await card.waitFor();
    assert.equal(await page.getByTestId('slurm-empty').textContent(), '当前暂无可见作业');
    assert.equal(await page.getByTestId('slurm-detect-note').count(), 0);
    const beforeEmpty = await captureRefresh(page);
    await page.evaluate(() => { const { state, send } = window.__slurmUi; state.slurm.status = 'loading'; send(); });
    await page.waitForFunction(() => document.querySelector('[data-testid="slurm-card"]').getAttribute('aria-busy') === 'true');
    const emptyRefresh = await assertRefreshStable(page, beforeEmpty, 'known-empty automatic refresh');
    await page.evaluate(() => { const { state, send } = window.__slurmUi; state.slurm.status = 'ready'; send(); });
    await page.waitForFunction(() => document.querySelector('[data-testid="slurm-card"]').getAttribute('aria-busy') === 'false');
    await assertRefreshStable(page, beforeEmpty, 'known-empty automatic refresh completion');
    await page.evaluate(() => {
      const { state, send, ownJobs } = window.__slurmUi;
      state.slurm.jobs = [
        { ...ownJobs[0], id: 'duplicate-42', partition: 'gpu-alpha', name: 'partition_alpha' },
        { ...ownJobs[0], id: 'duplicate-42', partition: 'gpu-beta', name: 'partition_beta' },
      ];
      send();
    });
    await page.waitForFunction(() => document.querySelectorAll('[data-testid="slurm-table"] tbody tr').length === 2);
    await page.evaluate(() => {
      const rows = document.querySelectorAll('[data-testid="slurm-table"] tbody tr');
      window.__slurmDuplicateRows = { alpha: rows[0], beta: rows[1] };
      const { state, send } = window.__slurmUi;
      state.slurm.jobs = [...state.slurm.jobs].reverse(); send();
    });
    await page.waitForFunction(() => document.querySelector('[data-testid="slurm-table"] tbody tr td:nth-child(2)').textContent === 'gpu-beta');
    const distinctPartitions = await page.getByTestId('slurm-table').evaluate(table => {
      const rows = table.querySelectorAll('tbody tr');
      return rows[0] === window.__slurmDuplicateRows.beta && rows[1] === window.__slurmDuplicateRows.alpha
        && rows[0].querySelector('td:nth-child(3)').textContent === 'partition_beta'
        && rows[1].querySelector('td:nth-child(3)').textContent === 'partition_alpha';
    });
    assert(distinctPartitions, 'jobs with the same ID in different partitions retain their own row nodes when reordered');
    await page.evaluate(() => {
      const { state, send, ownJobs } = window.__slurmUi;
      const jobs = Array.from({ length: 203 }, (_, index) => ({ ...ownJobs[0], id: String(300000 + index), name: `job_${index}` }));
      window.__slurmUi.largeJobs = jobs;
      state.slurm.jobs = jobs; send();
    });
    await page.getByTestId('slurm-pagination').waitFor();
    assert.equal(await card.locator('.count-tag').textContent(), '203', 'card count includes every job, not only the visible page');
    assert.equal(await card.locator('tbody tr').count(), 100);
    assert.equal(await page.getByTestId('slurm-page-number').textContent(), '1 / 3 页');
    assert.equal(await page.getByTestId('slurm-prev-page').isDisabled(), true);
    await verifyDenseQueueEnd(page, 'automatic-height dense queue');
    await page.getByTestId('slurm-next-page').click();
    assert.equal(await page.getByTestId('slurm-page-number').textContent(), '2 / 3 页');
    assert.equal(await card.locator('tbody tr').first().locator('td').first().textContent(), '300100');
    await page.getByTestId('slurm-next-page').click();
    assert.equal(await card.locator('tbody tr').count(), 3);
    assert.equal(await page.getByTestId('slurm-next-page').isDisabled(), true);
    await page.getByTestId('slurm-prev-page').click();
    await page.locator('.slurm-table-wrap').evaluate(element => { element.scrollTop = 220; element.scrollLeft = 210; });
    const beforeAutomatic = await captureRefresh(page);
    assert(beforeAutomatic.geometry.scrollTop > 0 && beforeAutomatic.geometry.scrollLeft > 0, 'refresh regression starts after scrolling in both directions');
    await page.evaluate(() => { const { state, send } = window.__slurmUi; state.slurm.status = 'loading'; send(); });
    await page.waitForFunction(() => document.querySelector('[data-testid="slurm-card"]').getAttribute('aria-busy') === 'true');
    const automaticRefresh = await assertRefreshStable(page, beforeAutomatic, 'paginated automatic refresh while loading');
    await page.evaluate(() => { const { state, send, largeJobs } = window.__slurmUi; state.slurm.status = 'ready'; state.slurm.jobs = largeJobs.map(job => ({ ...job, elapsed: '2-03:12:05', priority: 4381 })); send(); });
    await page.waitForFunction(() => document.querySelector('[data-testid="slurm-card"]').getAttribute('aria-busy') === 'false');
    await assertRefreshStable(page, beforeAutomatic, 'paginated automatic refresh after completion');
    assert.equal(await card.locator('tbody tr').first().locator('td').nth(5).textContent(), '2-03:12:05', 'automatic refresh updates values in place');
    assert.equal(await page.getByTestId('job-priority-300100').textContent(), '4,381', 'automatic refresh updates priority in place');
    assert.equal(await page.getByTestId('slurm-page-number').textContent(), '2 / 3 页', 'automatic refresh preserves the selected page');
    await captureRefresh(page);
    await page.evaluate(() => { const { state, send } = window.__slurmUi; state.slurm.status = 'loading'; send(); });
    await page.waitForFunction(() => document.querySelector('[data-testid="slurm-card"]').getAttribute('aria-busy') === 'true');
    await page.evaluate(() => { const { state, send } = window.__slurmUi; state.slurm.status = 'error'; state.slurm.error = '刷新读取超时'; send(); });
    await card.getByText('刷新读取超时 · 当前展示上次结果', { exact: true }).waitFor();
    assert.equal(await card.locator('.count-tag').textContent(), '203', 'failed refresh retains the last job count');
    assert.equal(await page.getByTestId('slurm-page-number').textContent(), '2 / 3 页', 'failed refresh retains the selected page');
    assert.equal(await page.getByTestId('slurm-table').evaluate(element => element === window.__slurmRefreshCapture.table), true, 'failed refresh retains the same table');
    assert.equal(await card.locator('tbody tr').count(), 100, 'failed refresh retains the last rows');
    await page.evaluate(() => { const { state, send, largeJobs } = window.__slurmUi; state.slurm.status = 'ready'; state.slurm.error = ''; state.slurm.jobs = largeJobs; send(); });
    await card.locator('.slurm-warning').waitFor({ state: 'hidden' });
    await page.getByTestId('slurm-next-page').click();
    assert.equal(await page.getByTestId('slurm-page-number').textContent(), '3 / 3 页');
    assert.equal(await card.locator('tbody tr').count(), 3);
    await page.evaluate(() => { const { state, send, largeJobs } = window.__slurmUi; state.slurm.jobs = largeJobs.slice(0, 105); send(); });
    await page.waitForFunction(() => document.querySelector('[data-testid="slurm-page-number"]').textContent === '2 / 2 页');
    assert.equal(await card.locator('tbody tr').count(), 5, 'shrinking queues clamp the page to the remaining last page');
    await page.getByTestId('slurm-scope-mine').click();
    await page.waitForFunction(() => document.querySelectorAll('[data-testid="slurm-table"] tbody tr').length === 3);
    assert.equal(await page.getByTestId('slurm-pagination').count(), 0, 'small queues omit pagination');
    await page.evaluate(() => { const { state, send, largeJobs } = window.__slurmUi; state.slurm.jobs = largeJobs; send(); });
    await page.getByTestId('slurm-pagination').waitFor();
    assert.equal(await page.getByTestId('slurm-page-number').textContent(), '1 / 3 页', 'changing scope resets the page');
    const resize = await verifyResize(page, sparseBaselines);
    const restart = await verifyPersistentRestart(errors);
    assert.deepEqual(errors, []);
    await fs.writeFile(path.join(output, 'slurm-ui-smoke.json'), JSON.stringify({ passed: true, headers: 11, scopes: ['mine', 'all'], themes: ['light', 'dark'], refresh: { manual: manualRefresh, automatic: automaticRefresh, knownEmpty: emptyRefresh, errorRetainsResults: true, distinctPartitionRowIdentity: distinctPartitions }, pagination: { total: 203, pageSize: 100, refreshStable: true, shrinkClamped: true }, resize, restart, layout, errors }, null, 2));
    console.log('Slurm UI smoke passed: queue layout and refresh, pagination, resizing, log following, and saved preferences after browser restart.');
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
