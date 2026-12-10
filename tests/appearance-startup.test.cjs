'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');
const ts = require('typescript');
const manifest = require('../src/themes/skins.json');
const root = path.resolve(__dirname, '..');

function loadTypeScript(file, resolveImport) {
  const exports = {};
  const source = fs.readFileSync(path.join(root, file), 'utf8');
  const { outputText } = ts.transpileModule(source, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
  });
  vm.runInNewContext(outputText, { exports, require: resolveImport }, { filename: file });
  return exports;
}

test('production startup emits a synchronous same-origin script using the shared skin manifest', () => {
  const registry = loadTypeScript('src/themes/registry.ts', () => ({ default: manifest }));
  const { default: config } = loadTypeScript('vite.config.ts', name => {
    if (name === 'vite') return { defineConfig: value => value };
    if (name === '@vitejs/plugin-vue') return { default: () => ({}) };
    return registry;
  });
  const plugin = config.plugins.find(item => item.name === 'lion-appearance-startup');
  const index = plugin.transformIndexHtml.handler(fs.readFileSync(path.join(root, 'index.html'), 'utf8'));
  assert(!/<script\b(?![^>]*\bsrc=)/i.test(index));
  let asset;
  plugin.generateBundle.call({ emitFile: emitted => { asset = emitted; } });
  assert.equal(asset.type, 'asset');
  assert(index.includes(`<script src="./${asset.fileName}"></script>`));
  assert(index.indexOf(asset.fileName) < index.indexOf('<body>'));
  assert.deepEqual(Array.from(registry.skins, skin => skin.id), manifest.skins);

  function startup(cachedSkin, cachedMode, systemDark) {
    const meta = {};
    const dataset = {};
    const color = {};
    const store = { 'lion-skin': cachedSkin, 'lion-theme': cachedMode };
    vm.runInNewContext(asset.source, {
      document: {
        documentElement: { dataset, style: { setProperty: (key, value) => { color[key] = value; } } },
        querySelector: () => meta,
      },
      matchMedia: () => ({ matches: systemDark }),
      localStorage: { getItem: key => store[key] },
    });
    assert.equal(color['--startup-color'], meta.content);
    return { dataset, meta: meta.content };
  }

  for (const skin of registry.skins) {
    for (const theme of ['light', 'dark']) {
      assert.deepEqual(startup(skin.id, theme, theme === 'light'), {
        dataset: { skin: skin.id, theme }, meta: skin.metaThemeColor[theme],
      });
    }
  }
  assert.equal(startup('unknown', 'system', true).dataset.skin, manifest.defaultSkin);
  assert.equal(startup('unknown', 'system', true).dataset.theme, 'dark');
});
