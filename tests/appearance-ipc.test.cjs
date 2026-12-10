'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');
const ts = require('typescript');

const source = fs.readFileSync(path.resolve(__dirname, '../src/api.ts'), 'utf8');
const compiled = ts.transpileModule(source, {
  compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
}).outputText;
const exportsForTest = {};
vm.runInNewContext(compiled, {
  exports: exportsForTest,
  window: {},
  ArrayBuffer,
  Uint8Array,
  require: () => ({ isTauri: () => false }),
});

test('background IPC normalizes raw buffers, byte arrays and sliced typed views', async () => {
  const { imageBytes } = exportsForTest;
  const expected = [137, 80, 78, 71, 13, 10, 26, 10];
  const raw = Uint8Array.from(expected).buffer;
  const padded = Uint8Array.from([0x00, ...expected, 0xff]);
  const dataView = new DataView(padded.buffer, 1, expected.length);
  for (const payload of [raw, expected, dataView, padded.subarray(1, -1)]) {
    const normalized = imageBytes(payload);
    assert(normalized instanceof Uint8Array);
    const blob = new Blob([normalized], { type: 'image/png' });
    assert.deepEqual([...new Uint8Array(await blob.arrayBuffer())], expected);
  }
});
