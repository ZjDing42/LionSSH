'use strict';

const { chromium } = require('playwright');
const fs = require('node:fs/promises');
const path = require('node:path');
const assert = require('node:assert/strict');

const origin = 'https://lion-appearance.test';
const dist = path.resolve(__dirname, '../dist');
const png = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGOoXffpPwAG5gMdbeS1iAAAAABJRU5ErkJggg==', 'base64');

(async () => {
  const browser = await chromium.launch({ headless: true, channel: 'chrome' });
  const page = await browser.newPage({ locale: 'en-US', colorScheme: 'light', viewport: { width: 1200, height: 800 } });
  const errors = [];
  page.on('pageerror', error => errors.push(error.message));
  page.on('console', msg => {
    if (msg.type() === 'error' && /Content Security Policy/.test(msg.text())) errors.push(msg.text());
  });
  try {
    const index = await fs.readFile(path.join(dist, 'index.html'), 'utf8');
    assert(!/<script\b(?![^>]*\bsrc=)/i.test(index), 'startup complies with script-src self');
    assert.match(index, /<script src="\.\/appearance-bootstrap\.js"><\/script>/);
    const security = JSON.parse(await fs.readFile(path.join(dist, '../src-tauri/tauri.conf.json'), 'utf8')).app.security;
    await page.route(`${origin}/**`, async route => {
      const { pathname } = new URL(route.request().url());
      const filename = path.resolve(dist, pathname === '/' ? 'index.html' : `.${pathname}`);
      assert(filename.startsWith(`${dist}${path.sep}`));
      await route.fulfill({ path: filename, headers: { 'Content-Security-Policy': security.csp } });
    });
    await page.addInitScript(() => {
      window.revokedBackgrounds = [];
      const revoke = URL.revokeObjectURL.bind(URL);
      URL.revokeObjectURL = url => { window.revokedBackgrounds.push(url); revoke(url); };
    });
    await page.goto(origin);
    await page.getByTestId('open-settings').click();
    assert.equal(await page.getByTestId('language-select').isVisible(), true);
    assert.equal(await page.getByTestId('theme-light').isVisible(), false);
    assert.equal(await page.getByRole('tablist').getAttribute('aria-orientation'), 'vertical');
    for (const name of ['general', 'appearance']) {
      const panel = await page.getByTestId(`settings-tab-${name}`).getAttribute('aria-controls');
      assert.equal(await page.locator(`#${panel}`).count(), 1);
    }
    await page.getByTestId('settings-tab-general').press('ArrowDown');
    assert.equal(await page.getByTestId('settings-tab-appearance').getAttribute('aria-selected'), 'true');
    assert.equal(await page.getByTestId('language-select').isVisible(), false);

    const classic = page.getByTestId('skin-classic');
    const slate = page.getByTestId('skin-slate');
    assert.match(await classic.innerText(), /Classic Frost[\s\S]*Default[\s\S]*In use/);
    assert.match(await slate.innerText(), /Matte Slate/);
    for (const mode of ['light', 'dark']) {
      await page.getByTestId(`theme-${mode}`).click();
      for (const [card, skin] of [[classic, 'classic'], [slate, 'slate']]) {
        const styles = await card.locator('.skin-preview').evaluate(element => ({
          skin: element.dataset.skin, mode: element.dataset.theme,
          canvas: getComputedStyle(element).backgroundImage,
          sidebar: getComputedStyle(element.querySelector('.skin-preview-sidebar')).backdropFilter,
          button: getComputedStyle(element.querySelector('.skin-preview-toolbar > span')).backgroundImage,
          memory: getComputedStyle(element.querySelector('.memory-meter > span')).backgroundColor,
          util: getComputedStyle(element.querySelector('.utilization-meter > span')).backgroundColor,
        }));
        assert.equal(styles.skin, skin);
        assert.equal(styles.mode, mode);
        assert.notEqual(styles.memory, styles.util);
        if (skin === 'classic') {
          assert.equal(styles.canvas.match(/radial-gradient/g)?.length, 2);
          assert.match(styles.sidebar, /blur/);
          assert.match(styles.button, /linear-gradient/);
        } else {
          assert.equal(styles.canvas, 'none');
          assert.equal(styles.button, 'none');
        }
        await card.click();
        assert.equal(await card.getAttribute('aria-pressed'), 'true');
        assert.equal(await page.locator('html').getAttribute('data-theme'), mode);
        assert.equal(await page.locator('html').getAttribute('data-skin'), skin);
        assert.deepEqual(await page.locator('.sidebar').evaluate(el => {
          const css = getComputedStyle(el);
          return [css.paddingTop, css.paddingLeft, css.paddingBottom];
        }), skin === 'classic' ? ['32px', '18px', '8px'] : ['20px', '14px', '8px']);
        assert.match(await page.locator('body').evaluate(el => getComputedStyle(el).fontFamily), /Segoe UI Variable Text/);
      }
    }
    assert.equal(await page.locator('meta[name="theme-color"]').getAttribute('content'), '#22252d');
    assert.equal(await page.evaluate(() => localStorage.getItem('lion-skin')), 'slate');

    const range = page.getByTestId('background-opacity-range');
    const number = page.getByTestId('background-opacity-value');
    const blurRange = page.getByTestId('background-blur-range');
    const blurNumber = page.getByTestId('background-blur-value');
    const file = page.getByTestId('background-file');
    const thumbnail = page.getByTestId('background-thumbnail');
    const initialValue = await number.inputValue();
    assert.equal(initialValue, '30');
    assert.equal(await blurNumber.inputValue(), '45');
    assert(await range.isDisabled() && await number.isDisabled());
    assert(await blurRange.isDisabled() && await blurNumber.isDisabled());
    await file.setInputFiles({ name: 'wallpaper.png', mimeType: 'image/png', buffer: png });
    await thumbnail.waitFor();
    const oldUrl = await thumbnail.getAttribute('src');
    assert.match(oldUrl, /^blob:/);
    assert.equal(await page.locator('html').getAttribute('data-has-bg'), 'true');
    assert.equal(await page.locator('.app-shell').evaluate(el => getComputedStyle(el).backgroundColor), 'rgba(0, 0, 0, 0)');
    assert.match(await page.locator('.app-background').evaluate(el => getComputedStyle(el, '::after').backdropFilter), /blur/);
    await range.evaluate(input => { input.value = '62'; input.dispatchEvent(new Event('input', { bubbles: true })); });
    assert.equal(await number.inputValue(), '62');
    assert.equal(await page.locator('.app-background img').evaluate(img => getComputedStyle(img).opacity), '0.62');
    assert.equal(await page.evaluate(() => localStorage.getItem('lion-background-opacity')), null);
    await range.dispatchEvent('change');
    assert.equal(await page.evaluate(() => localStorage.getItem('lion-background-opacity')), '62');

    await number.fill('');
    assert.equal(await number.inputValue(), '');
    assert.equal(await range.inputValue(), '62');
    await number.fill('27.6');
    assert.equal(await range.inputValue(), '28');
    assert.equal(await number.inputValue(), '27.6');
    await number.press('Enter');
    assert.equal(await number.inputValue(), '28');
    await number.fill('120');
    assert.equal(await range.inputValue(), '100');
    await number.press('Tab');
    assert.equal(await number.inputValue(), '100');
    await number.fill('-9');
    await number.press('Enter');
    assert.equal(await number.inputValue(), '0');
    await number.fill('44');
    await number.press('Enter');
    await number.fill('');
    await number.press('Enter');
    assert.equal(await number.inputValue(), '44');

    // Blur slider & synced numeric input (0-100% -> 0-40px)
    await blurRange.evaluate(input => { input.value = '0'; input.dispatchEvent(new Event('input', { bubbles: true })); });
    assert.equal(await blurNumber.inputValue(), '0');
    assert.equal(await page.locator('html').evaluate(el => el.style.getPropertyValue('--app-bg-blur')), '0px');
    assert.equal(await page.locator('html').evaluate(el => el.style.getPropertyValue('--app-bg-scale')), '1');
    assert.equal(await page.evaluate(() => localStorage.getItem('lion-background-blur')), null);
    await blurRange.dispatchEvent('change');
    assert.equal(await page.evaluate(() => localStorage.getItem('lion-background-blur')), '0');
    await blurNumber.fill('100');
    await blurNumber.press('Enter');
    assert.equal(await blurRange.inputValue(), '100');
    assert.equal(await page.locator('html').evaluate(el => el.style.getPropertyValue('--app-bg-blur')), '40px');
    await blurNumber.fill('140');
    await blurNumber.press('Tab');
    assert.equal(await blurNumber.inputValue(), '100');
    await blurNumber.fill('50');
    await blurNumber.press('Enter');
    assert.equal(await page.locator('html').evaluate(el => el.style.getPropertyValue('--app-bg-blur')), '20px');

    await file.setInputFiles({ name: 'replacement.png', mimeType: 'image/png', buffer: png });
    await page.waitForFunction(url => window.revokedBackgrounds.includes(url), oldUrl);
    await page.setViewportSize({ width: 420, height: 440 });
    await page.waitForFunction(() => document.querySelector('[role="tablist"]')?.getAttribute('aria-orientation') === 'horizontal');
    await page.getByTestId('settings-tab-appearance').press('ArrowLeft');
    assert.equal(await page.getByTestId('language-select').isVisible(), true);
    await page.getByTestId('settings-tab-general').press('ArrowRight');
    const bounds = await page.getByTestId('settings-dialog').evaluate(element => {
      const box = element.getBoundingClientRect();
      const content = element.querySelector('.settings-content:not([hidden])');
      return { inside: box.left >= 0 && box.right <= innerWidth && box.bottom <= innerHeight,
        horizontal: content.scrollWidth > content.clientWidth, vertical: content.scrollHeight > content.clientHeight };
    });
    assert.deepEqual(bounds, { inside: true, horizontal: false, vertical: true });
    await range.scrollIntoViewIfNeeded();
    assert(await range.isVisible());

    // The early startup script applies cached skin and mode even before the Vue bundle loads.
    const blockBundle = route => route.abort();
    await page.route('**/assets/*.js', blockBundle);
    await page.reload();
    assert.equal(await page.locator('html').getAttribute('data-skin'), 'slate');
    assert.equal(await page.locator('html').getAttribute('data-theme'), 'dark');
    assert.equal(await page.locator('meta[name="theme-color"]').getAttribute('content'), '#22252d');
    await page.unroute('**/assets/*.js', blockBundle);
    await page.reload();
    await page.getByTestId('open-settings').click();
    await page.getByTestId('settings-tab-appearance').click();
    await thumbnail.waitFor();
    assert.equal(await number.inputValue(), '44');
    assert.equal(await blurNumber.inputValue(), '50');
    const currentUrl = await thumbnail.getAttribute('src');
    await page.getByTestId('background-clear').click();
    await thumbnail.waitFor({ state: 'hidden' });
    assert.equal(await page.locator('html').getAttribute('data-has-bg'), null);
    assert(await range.isDisabled() && await number.isDisabled());
    assert(await blurRange.isDisabled() && await blurNumber.isDisabled());
    assert.equal(await number.inputValue(), '44');
    assert.equal(await blurNumber.inputValue(), '50');
    assert(await page.evaluate(url => window.revokedBackgrounds.includes(url), currentUrl));

    // Native-looking reads resolve only when released, so both stale-response
    // paths are exercised with an actual pending Promise.
    await page.addInitScript(bytes => {
      let onAppearance = () => {};
      let urls = 0;
      const createObjectURL = URL.createObjectURL.bind(URL);
      URL.createObjectURL = blob => { urls++; return createObjectURL(blob); };
      const pending = new Map();
      const returned = [];
      window.appearanceFixture = {
        emit: (revision, file) => onAppearance({ skin: 'slate', revision, background: { file, revision, opacity: 44 } }),
        waiting: revision => pending.has(revision),
        release: revision => pending.get(revision)(),
        returned,
        urlCount: () => urls,
      };
      window.lion = {
        getInitial: async () => ({ profiles: [], states: [], version: 'test' }),
        getSshConfigSettings: async () => ({ path: '/original', exists: true, hostCount: 2 }),
        previewSshConfigPath: async path => ({
          devices: path === '/switch' ? ['Device Alpha'] : [],
          unlinked: path === '/switch' ? ['Device Beta'] : [],
          token: 'reviewed-' + path,
        }),
        setSshConfigPath: async (path, token) => {
          (window.appliedPaths ||= []).push([path, token]);
          return { path, exists: true, hostCount: 1 };
        },
        onState: () => () => {},
        onHostKey: () => () => {},
        onAppearance: callback => { onAppearance = callback; return () => {}; },
        getBackgroundImage: async revision => {
          if (revision !== 2) await new Promise(resolve => pending.set(revision, resolve));
          returned.push(revision);
          return Uint8Array.from(bytes);
        },
      };
    }, [...png]);
    await page.reload();
    await page.getByTestId('open-settings').waitFor();
    const wallpaper = page.locator('.app-background img');
    await page.evaluate(() => window.appearanceFixture.emit(1, 'background-old.png'));
    await page.waitForFunction(() => window.appearanceFixture.waiting(1));
    await page.evaluate(() => window.appearanceFixture.emit(2, 'background-new.png'));
    await wallpaper.waitFor();
    const latest = await wallpaper.getAttribute('src');
    let blobCount = await page.evaluate(() => window.appearanceFixture.urlCount());
    await page.evaluate(() => window.appearanceFixture.release(1));
    await page.waitForFunction(() => window.appearanceFixture.returned.includes(1));
    assert.equal(await page.evaluate(() => window.appearanceFixture.urlCount()), blobCount);
    assert.equal(await wallpaper.getAttribute('src'), latest);
    await page.evaluate(() => window.appearanceFixture.emit(3, 'background-pending.png'));
    await page.waitForFunction(() => window.appearanceFixture.waiting(3));
    await page.evaluate(() => window.appearanceFixture.emit(4, null));
    await wallpaper.waitFor({ state: 'hidden' });
    blobCount = await page.evaluate(() => window.appearanceFixture.urlCount());
    await page.evaluate(() => window.appearanceFixture.release(3));
    await page.waitForFunction(() => window.appearanceFixture.returned.includes(3));
    assert.equal(await page.evaluate(() => window.appearanceFixture.urlCount()), blobCount);
    assert.equal(await page.locator('html').getAttribute('data-has-bg'), null);
    // Confirm the exact reviewed path. Cancelling or typing a new path must
    // invalidate the old confirmation, including when only aliases disappear.
    await page.getByTestId('open-settings').click();
    const configPath = page.locator('#settings-ssh-config-input');
    const review = page.getByTestId('ssh-sync-confirm');
    await configPath.fill('/switch');
    await configPath.press('Enter');
    await review.waitFor();
    assert.match(await review.innerText(), /Device Alpha/);
    assert.match(await review.innerText(), /Device Beta/);
    await review.locator('button.secondary').click();
    assert.equal(await configPath.inputValue(), '/original');
    assert.equal(await page.evaluate(() => window.appliedPaths), undefined);
    await configPath.fill('/switch');
    await configPath.press('Enter');
    await review.waitFor();
    await configPath.fill('/safe');
    await review.waitFor({ state: 'hidden' });
    await configPath.press('Enter');
    await page.waitForFunction(() => window.appliedPaths?.length === 1);
    await configPath.fill('/switch');
    await configPath.press('Enter');
    await review.locator('button.danger').click();
    await page.waitForFunction(() => window.appliedPaths.length === 2);
    assert.deepEqual(await page.evaluate(() => window.appliedPaths),
      [['/safe', 'reviewed-/safe'], ['/switch', 'reviewed-/switch']]);
    await page.getByTestId('settings-close').click();
    assert.deepEqual(errors, []);
    console.log('Appearance previews, startup cache, web image persistence, opacity controls and narrow layout passed.');
  } finally {
    await browser.close();
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
