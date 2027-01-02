'use strict';
const fs = require('node:fs');
const vm = require('node:vm');
const path = require('node:path');
const test = require('node:test');
const assert = require('node:assert/strict');
const ts = require('typescript');
const tree = {};
const filename = path.resolve(__dirname, '../src/file-tree.ts');
vm.runInNewContext(ts.transpileModule(fs.readFileSync(filename, 'utf8'), {
  compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
}).outputText, { exports: tree }, { filename });
const { selectionRoots, fileWindow, FILE_ROW_HEIGHT, pruneListings } = tree;

test('file selection keeps order and excludes only children of selected directories', () => {
  const paths = ['/a/x/y', '/ab', '/a/x', '/a', '/b/x', '/b/y', '/a2', '/其它/文件', '/其它'];
  const entries = paths.map(path => ({ path, directory: ['/a', '/a/x', '/其它'].includes(path) }));
  assert.deepEqual(selectionRoots(entries).map(e => e.path), ['/ab', '/a', '/b/x', '/b/y', '/a2', '/其它']);
  const flat = Array.from({ length: 10000 }, (_, i) => ({ path: '/frame/' + i, directory: false }));
  assert.strictEqual(selectionRoots(flat), flat);
});

test('virtual file rows retain scroll height and keep editors outside the viewport mounted', () => {
  const rows = Array.from({ length: 3000 }, (_, index) => ({ entry: { path: '/' + index }, depth: 0 }));
  for (const top of [0, 12345, 89300, 120000]) {
    for (const pin of [-1, 0, 123, 2999]) {
      const { items, bottom } = fileWindow(rows, top, 700, pin);
      assert.ok(items.length < 80);
      if (pin >= 0) assert.equal(items.filter(row => row.entry === rows[pin].entry).length, 1);
      let y = 0;
      for (const row of items) {
        y += row.gap;
        assert.equal(row.entry.path, '/' + y / FILE_ROW_HEIGHT);
        y += FILE_ROW_HEIGHT;
      }
      assert.equal(y + bottom, rows.length * FILE_ROW_HEIGHT);
      const first = Math.floor(Math.min(top, 89300) / FILE_ROW_HEIGHT);
      assert.ok(items.some(({ entry }) => entry === rows[first].entry));
    }
  }
});

test('directory cache expires old listings but pins open reachable branches', () => {
  const listing = { '/root': [{ directory: true, path: '/root/open' }], '/root/open': [{ path: '/root/open/a' }] };
  const expanded = new Set(['/root/open', '/stale']);
  listing['/stale'] = Array(1000).fill({});
  for (let i = 0; i < 41; i++) {
    listing['/cache-' + i] = Array(1000).fill({});
    pruneListings(listing, '/root', expanded);
  }
  assert.ok(listing['/root'] && listing['/root/open'] && listing['/cache-40']);
  assert.equal(listing['/stale'], undefined);
  assert.ok(Object.values(listing).reduce((n, items) => n + items.length, 0) <= 8192);
  for (let i = 0; i < 100; i++) listing['/empty-' + i] = [];
  pruneListings(listing, '/root', expanded);
  assert.equal(Object.keys(listing).length, 64);
  assert.ok(listing['/root/open'] && listing['/empty-99']);
});
