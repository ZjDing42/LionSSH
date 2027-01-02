'use strict';
// Real renderer with isolated GPU samples; no native service or SSH connection.
const { chromium } = require('playwright');
const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const path = require('node:path');
const { pathToFileURL } = require('node:url');
const root = path.resolve(__dirname, '..');
const output = path.join(root, 'test-output');

async function fixture(page) {
  await page.addInitScript(() => {
    const clone = value => JSON.parse(JSON.stringify(value));
    const cards = [
      { utilization: 65, memoryUsedMiB: 18119, memoryTotalMiB: 24576, idle: false, computeProcesses: 1 },
      { utilization: 0, memoryUsedMiB: 15, memoryTotalMiB: 24576, idle: true, computeProcesses: 0 },
      { utilization: null, memoryUsedMiB: null, memoryTotalMiB: null, idle: false, computeProcesses: 0 },
      { utilization: 100, memoryUsedMiB: 24576, memoryTotalMiB: 24576, idle: false, computeProcesses: 2 },
      { utilization: 2, memoryUsedMiB: 0, memoryTotalMiB: 24576, idle: true, computeProcesses: 0 },
      { utilization: 30, memoryUsedMiB: 1024, memoryTotalMiB: null, idle: false, computeProcesses: 1 },
      { utilization: 68, memoryUsedMiB: 21225, memoryTotalMiB: 24576, idle: false, computeProcesses: 1 },
      { utilization: 0, memoryUsedMiB: 15, memoryTotalMiB: 24576, idle: true, computeProcesses: 0 },
    ].map((card, index) => ({ index, uuid: `fixture-gpu-${index}`, name: [
      'NVIDIA RTX PRO 5000 Blackwell', 'NVIDIA RTX PRO 6000 Blackwell Workstation Edition',
    ][index] ?? 'NVIDIA GeForce RTX 4090', stableCount: 2, ...card }));
    const gpu = { enabled: true, intervalSec: 5, idleUtil: 5, idleMemoryMiB: 512, stableSamples: 2 };
    const profile = { id: 'gpu-fixture', name: 'GPU 服务器', host: 'gpu.example', port: 22, username: 'user', authType: 'key', keyPath: '', autoReconnect: true, gpu, tunnels: [] };
    const state = { profileId: profile.id, status: 'connected', gpu: { status: 'ready', availability: 'available', cards, total: cards.length, idleCount: 2, intervalSec: 5, lastUpdated: Date.now(), nextPollAt: Date.now() + 5000 }, tunnels: [], events: [] };
    let onState = () => {};
    let onLanguage = () => {};
    window.__gpuUi = { state, send() { onState(clone(state)); } };
    window.lion = {
      setGpuScope: async (id, scope) => {
        if (id !== profile.id) throw Error('Unexpected GPU target');
        state.gpu.effectiveScope = scope;
        window.__gpuUi.send();
        return clone(profile);
      },
      getInitial: async () => ({ profiles: [clone(profile)], states: [clone(state)], version: '1.9.2', theme: { preference: 'light', resolved: 'light' }, language: { preference: 'zh', resolved: 'zh' } }),
      setTheme: async preference => ({ preference, resolved: preference }),
      setLanguage: async preference => { const next = { preference, resolved: preference }; onLanguage(next); return next; },
      onState: callback => { onState = callback; return () => {}; },
      onLanguage: callback => { onLanguage = callback; return () => {}; },
      onTheme: () => () => {}, onHostKey: () => () => {}, onShutdown: () => () => {},
    };
  });
}

async function checkCountdown(page) {
  const counters = await page.evaluate(async () => {
    const { state, send } = window.__gpuUi;
    const dateFormat = Intl.DateTimeFormat;
    const numberFormat = Number.prototype.toLocaleString;
    const now = Date.now;
    const original = { ...state.gpu };
    const result = { dates: 0, priorities: 0 };
    const priority = 7654321;
    try {
      Intl.DateTimeFormat = new Proxy(dateFormat, {
        construct(target, args) { result.dates++; return new target(...args); },
      });
      Number.prototype.toLocaleString = function (...args) {
        if (Number(this) === priority) result.priorities++;
        return numberFormat.apply(this, args);
      };
      const start = now();
      state.gpu.lastUpdated = start;
      state.gpu.nextPollAt = start + 5000;
      state.slurm = { availability: 'available', status: 'ready', scope: 'mine', lastUpdated: start,
        jobs: Array.from({ length: 100 }, (_, i) => ({
          id: String(i + 1), partition: 'gpu', name: 'train', user: 'user', priority,
          stateCode: 'R', stateLabel: 'running', stateTone: 'positive', elapsed: '0:01', nodes: 1, nodeList: 'gpu01',
        })),
      };
      state.events = Array.from({ length: 40 }, (_, i) => ({ id: String(i), time: start - i, level: 'info', message: 'test' }));
      send();
      await Promise.resolve();
      result.initial = result.priorities;
      result.events = document.querySelectorAll('.event-line').length;
      const read = () => document.querySelector('[data-testid=gpu-countdown]').textContent;
      const ring = document.querySelector('[data-testid=gpu-progress-ring]');
      result.startProgress = Number(ring.dataset.progress);
      result.before = read();
      result.priorities = 0;
      await new Promise(resolve => setTimeout(resolve, 2100));
      result.after = read();
      result.endProgress = Number(ring.dataset.progress);
      result.animations = ring.querySelector('.gpu-progress-value').getAnimations().length;
      Date.now = () => start + 6000;
      document.dispatchEvent(new Event('visibilitychange'));
      await Promise.resolve();
      result.resumed = read();
      result.resumedProgress = Number(ring.dataset.progress);
      return result;
    } finally {
      Date.now = now;
      Intl.DateTimeFormat = dateFormat;
      Number.prototype.toLocaleString = numberFormat;
      state.gpu = original;
      state.events = [];
      delete state.slurm;
      send();
    }
  });
  assert.ok(counters.initial > 0 && counters.events === 40);
  assert.notEqual(counters.before, counters.after);
  assert.ok(counters.startProgress > counters.endProgress && counters.endProgress > 0, 'ring advances with countdown');
  assert.equal(counters.animations, 0, 'no continuous SVG repaint between updates');
  assert.equal(counters.resumedProgress, 0, 'visibility change realigns the ring to the deadline');
  assert.equal(counters.resumed, '0 秒');
  assert.equal(counters.priorities, 0, 'countdown must not render the job table');
  assert.equal(counters.dates, 0, 'reuse cached date formatters for jobs and events');
}

async function inspect(page, language, clamps = false) {
  const rows = await page.locator('.gpu-detail').evaluateAll(cards => cards.map(card => {
    const measure = selector => {
      const meter = card.querySelector(selector);
      const fill = meter.firstElementChild;
      const label = meter.previousElementSibling;
      const bounds = meter.getBoundingClientRect();
      const fillBounds = fill.getBoundingClientRect();
      const cardBounds = card.getBoundingClientRect();
      const labelBounds = label.getBoundingClientRect();
      const style = getComputedStyle(meter);
      return { width: bounds.width, fillWidth: fillBounds.width, percent: meter.getAttribute('aria-valuenow'), text: meter.getAttribute('aria-valuetext'), label: label.textContent, color: getComputedStyle(fill).backgroundColor, minWidth: getComputedStyle(fill).minWidth, padding: [style.paddingTop, style.paddingRight, style.paddingBottom, style.paddingLeft], unknown: meter.classList.contains('unknown'), role: meter.getAttribute('role'), top: bounds.top, bottom: bounds.bottom, labelBottom: labelBounds.bottom, inside: bounds.left >= cardBounds.left && bounds.right <= cardBounds.right && bounds.bottom <= cardBounds.bottom };
    };
    return { utilization: measure('.utilization-meter'), memory: measure('.memory-meter') };
  }));
  assert.equal(rows.length, 8);
  const expectedUtilization = [65, 0, null, 100, 2, 30, clamps ? 100 : 68, 0];
  const expectedMemory = [18119 / 24576 * 100, 15 / 24576 * 100, null, 100, 0, null, clamps ? 100 : 21225 / 24576 * 100, clamps ? 0 : 15 / 24576 * 100];
  for (let index = 0; index < rows.length; index++) {
    const row = rows[index];
    assert.notEqual(row.utilization.color, row.memory.color, `GPU ${index} needs distinct metric colors`);
    assert(row.memory.top > row.utilization.bottom, `GPU ${index} meters must be stacked`);
    for (const [name, expected] of [['utilization', expectedUtilization[index]], ['memory', expectedMemory[index]]]) {
      const metric = row[name];
      assert.deepEqual(metric.padding, ['0px', '0px', '0px', '0px']);
      assert(['0px', 'auto'].includes(metric.minWidth));
      assert.equal(metric.role, 'progressbar');
      assert(metric.width > 100 && metric.inside, `GPU ${index} ${name} meter stays inside its card`);
      assert(metric.top >= metric.labelBottom, `GPU ${index} ${name} label precedes its meter`);
      assert(metric.label.includes(name === 'utilization' ? language === 'zh' ? 'GPU 利用率' : 'GPU utilization' : language === 'zh' ? '显存占用' : 'VRAM usage'));
      assert.equal(metric.unknown, expected === null, `GPU ${index} ${name} unknown state`);
      if (expected === null) {
        assert.equal(metric.percent, null, 'unknown values omit aria-valuenow');
        assert.equal(metric.fillWidth, 0, 'unknown values have no fake fill');
        assert.equal(metric.text, language === 'zh' ? '未知' : 'Unknown');
      } else {
        assert(Math.abs(Number(metric.percent) - expected) < 0.001, `GPU ${index} ${name} value matches sample`);
        assert(Math.abs(metric.fillWidth - metric.width * expected / 100) < 1, `GPU ${index} ${name} bar width matches sample`);
      }
    }
  }
  assert.equal(rows[1].utilization.fillWidth, 0, 'idle 0% utilization has no minimum fill');
  assert.equal(rows[4].memory.fillWidth, 0, '0 MiB has no minimum fill');
  const layout = await page.evaluate(() => ({ width: innerWidth, contentWidth: document.documentElement.scrollWidth }));
  assert(layout.contentWidth <= layout.width + 1, `page must fit the viewport: ${JSON.stringify(layout)}`);
  return { rows, layout };
}

async function main() {
  await fs.mkdir(output, { recursive: true });
  const browser = await chromium.launch({ headless: true, channel: 'chrome', args: ['--allow-file-access-from-files'] });
  const page = await browser.newPage({ locale: 'zh-CN', viewport: { width: 1500, height: 1400 } });
  const errors = [];
  const reports = [];
  page.on('pageerror', error => errors.push(error.message));
  try {
    await fixture(page);
    await page.goto(pathToFileURL(path.join(root, 'dist/index.html')).href);
    await page.getByTestId('gpu-card').waitFor();
    await checkCountdown(page);
    const toggle = page.getByTestId('gpu-scope-toggle');
    assert.equal((await toggle.innerText()).trim(), '全部');
    await toggle.locator('svg').click();
    assert.equal((await toggle.innerText()).trim(), '个人');
    await toggle.click();
    assert.equal((await toggle.innerText()).trim(), '全部');
    const original = await page.evaluate(() => window.__gpuUi.state.gpu);
    for (const [mode, jobGpuStatus] of [['user-process', null], ['node', null], ['slurm-job', 'no-running-jobs'], ['slurm-job', 'no-job-gpus']]) {
      await page.evaluate(({mode, jobGpuStatus}) => {
        const { state, send } = window.__gpuUi;
        state.slurm = { jobs: [], status: 'ready', availability: mode === 'user-process' ? 'absent' : 'available' };
        Object.assign(state.gpu, {scopeMode: mode, jobGpuStatus, effectiveScope: mode === 'node' ? 'all' : 'mine', cards: [], total: 0, idleCount: 0});
        send();
      }, {mode, jobGpuStatus});
      assert.match(await page.locator('.gpu-number').innerText(), /0\s*\/\s*0/);
      assert.equal(await page.locator('.gpu-warning').count(), 0);
      assert.equal(await page.getByTestId('gpu-progress-ring').count(), 1);
    }
    await page.evaluate(() => {
      const { state, send } = window.__gpuUi;
      Object.assign(state.gpu, {scopeMode:'node', effectiveScope:'all', availability:'unavailable', status:'loading', error:'bash: nvidia-smi: command not found'});
      send();
    });
    assert.equal(await page.locator('.gpu-warning').count(), 0);
    await page.evaluate(original => {
      const { state, send } = window.__gpuUi;
      delete state.slurm;
      state.gpu = original;
      send();
    }, original);
    await page.getByRole('button', { name: '查看显卡详情', exact: true }).click();
    await page.getByTestId('gpu-utilization-meter').first().waitFor();
    for (const selector of ['.gpu-bottom', '.gpu-detail-grid']) {
      assert.equal(await page.locator(selector).evaluate(e => getComputedStyle(e).borderTopWidth), '0px');
    }
    assert.equal(await page.locator('.gpu-detail > strong').first().textContent(), 'NVIDIA RTX PRO 5000 Blackwell');
    for (const language of ['zh', 'en']) {
      for (const [skin, theme] of ['classic', 'slate'].flatMap(skin => ['light', 'dark'].map(theme => [skin, theme]))) {
        await page.getByTestId('open-settings').click();
        await page.getByTestId('language-select').selectOption(language);
        await page.getByTestId('settings-tab-appearance').click();
        await page.getByTestId(`skin-${skin}`).click();
        await page.getByTestId(`theme-${theme}`).click();
        await page.getByTestId('settings-close').click();
        await page.waitForFunction(theme => document.documentElement.dataset.theme === theme, theme);
        for (const width of [1500, 800]) {
          await page.setViewportSize({ width, height: 1400 });
          const report = await inspect(page, language);
          if (width === 800) {
            assert(await page.locator('.gpu-detail > strong').nth(1).evaluate(title => {
              const range = document.createRange();
              range.selectNodeContents(title);
              const bounds = title.getBoundingClientRect();
              const lines = [...range.getClientRects()];
              return lines.length > 1 && lines.every(line => line.right <= bounds.right + 1);
            }), 'long GPU model wraps within the card');
          }
          reports.push({ language, skin, theme, width, ...report });
          if (language === 'zh') await page.getByTestId('gpu-card').screenshot({ path: path.join(output, `gpu-meters-${skin}-${theme}-${width}.png`), animations: 'disabled' });
        }
      }
    }
    await page.evaluate(() => {
      const { state, send } = window.__gpuUi;
      Object.assign(state.gpu.cards[6], { utilization: 150, memoryUsedMiB: 50000 });
      Object.assign(state.gpu.cards[7], { utilization: -5, memoryUsedMiB: -1 });
      send();
    });
    await page.waitForFunction(() => [...document.querySelectorAll('.gpu-meter > span')].every(fill => fill.getAnimations().every(animation => animation.playState === 'finished')));
    await inspect(page, 'en', true);
    await page.evaluate(() => { window.__gpuUi.state.status = 'disconnected'; window.__gpuUi.send(); });
    assert.equal(await page.locator('.gpu-detail.idle').count(), 0, 'stale samples do not retain idle badge styling');
    await inspect(page, 'en', true);
    assert.deepEqual(errors, []);
    await fs.writeFile(path.join(output, 'gpu-ui-smoke.json'), JSON.stringify({ passed: true, reports, errors }, null, 2));
    console.log('GPU UI smoke passed: utilization and VRAM widths, distinct colors, idle/unknown/stale samples, bilingual labels, light/dark themes and 800/1500px layouts.');
  } finally { await browser.close(); }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
