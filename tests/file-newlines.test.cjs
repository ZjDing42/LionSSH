'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');
const ts = require('typescript');
const { EditorState, Transaction } = require('@codemirror/state');
const { history, undo, redo, isolateHistory } = require('@codemirror/commands');
function load(name, imports = {}) {
  const file = path.join(__dirname, '../src', name + '.ts');
  const exports = {};
  vm.runInNewContext(ts.transpileModule(fs.readFileSync(file, 'utf8'), {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
  }).outputText, { exports, require: id => imports[id] ?? require(id) }, { filename: file });
  return exports;
}
const versions = load('file-version');
const { createFileDocument } = load('file-newlines', { './file-version': versions });

function editor(source) {
  const document = createFileDocument(source);
  const view = { state: EditorState.create({ doc: document.doc, extensions: [...document.extensions, history()] }), dispatch(transaction) { view.state = transaction.state; } };
  return { view, document, text: () => document.serialize(view.state), edit: spec => view.dispatch(view.state.update({ annotations: isolateHistory.of('full'), ...spec })) };
}

test('LF, CRLF, CR and mixed boundaries display as lines and round-trip unchanged', () => {
  for (const source of ['', 'abc', '\n', 'a\nb\n', 'a\r\nb\r\n', '\ra\rb\r', 'a\r\nb\nc\rd\r\n']) {
    const e = editor(source);
    assert.equal(e.view.state.doc.lines, source.split(/\r\n?|\n/).length);
    assert.equal(e.text(), source);
    e.edit({ changes: { from: 0, insert: 'X' } });
    assert.equal(e.text(), 'X' + source);
    assert.equal(undo(e.view), true); assert.equal(e.text(), source);
    assert.equal(redo(e.view), true); assert.equal(e.text(), 'X' + source);
  }
});

test('mixed newline deletion, multi-range edits and grouped undo preserve original separators', () => {
  const e = editor('a\rb\nc\rd\r');
  e.edit({ changes: [{ from: 1, to: 2, insert: '' }, { from: 5, insert: '\nX' }] });
  assert.equal(e.text(), 'ab\nc\rX\rd\r');
  undo(e.view); assert.equal(e.text(), 'a\rb\nc\rd\r');
  redo(e.view); assert.equal(e.text(), 'ab\nc\rX\rd\r');
  const grouped = editor('a\r\n\nb\rc');
  grouped.edit({ changes: { from: 1, to: 2 }, annotations: Transaction.userEvent.of('delete.backward') });
  grouped.edit({ changes: { from: 1, to: 2 }, annotations: Transaction.userEvent.of('delete.backward') });
  assert.equal(grouped.text(), 'ab\rc');
  undo(grouped.view); assert.equal(grouped.text(), 'a\r\n\nb\rc');
  redo(grouped.view); assert.equal(grouped.text(), 'ab\rc');
});

test('inserted and pasted lines use the file convention; external replacement restores its own endings', () => {
  const e = editor('a\r\nb\r\n');
  e.edit({ changes: { from: 1, insert: '\rX\nY\r\nZ' } });
  assert.equal(e.text(), 'a\r\nX\r\nY\r\nZ\r\nb\r\n');
  e.edit(e.document.replace(e.view.state, '\rprogress\nlast'));
  assert.equal(e.text(), '\rprogress\nlast');
  e.edit({ changes: { from: e.view.state.doc.length, insert: '\nnew' } });
  assert.equal(e.text(), '\rprogress\nlast\rnew');
  undo(e.view); undo(e.view);
  assert.equal(e.text(), 'a\r\nX\r\nY\r\nZ\r\nb\r\n');
});

test('large training progress logs stay in short lines and retain every original CR on save', () => {
  const source = '\rTraining progress: 10%|#         | 100/1000 [00:01<00:09, 100it/s]'.repeat(28000) + '\ncompleted\n';
  const e = editor(source);
  assert.ok(Buffer.byteLength(source) > 1024 * 1024);
  assert.equal(e.view.state.doc.lines, 28003);
  assert.ok(e.view.state.doc.line(2).length < 100);
  e.edit({ changes: { from: e.view.state.doc.length, insert: 'checked' } });
  assert.equal(e.text(), source + 'checked');
  undo(e.view); assert.equal(e.text(), source);
});

test('mixed newline edits match raw string splices through repeated undo and redo', () => {
  const source = 'one\r\ntwo\nthree\rfour\r\nfive\n';
  const e = editor(source), snapshots = [source];
  let raw = source, seed = 4238;
  const random = max => { seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0; return seed % max; };
  for (let turn = 0; turn < 60; turn++) {
    const positions = [0];
    for (let i = 0; i < raw.length;) { i += raw.slice(i, i + 2) === '\r\n' ? 2 : 1; positions.push(i); }
    const from = random(positions.length), to = from + random(positions.length - from);
    const insert = ['x', '\n', '\rX\nY', '\r\nZ', ''][random(5)];
    if (from === to && !insert) continue;
    raw = raw.slice(0, positions[from]) + insert.replace(/\r\n?|\n/g, '\r\n') + raw.slice(positions[to]);
    e.edit({ changes: { from, to, insert } });
    assert.equal(e.text(), raw, `edit ${turn}`); snapshots.push(raw);
  }
  for (let i = snapshots.length - 2; i >= 0; i--) { assert.equal(undo(e.view), true); assert.equal(e.text(), snapshots[i]); }
  for (let i = 1; i < snapshots.length; i++) { assert.equal(redo(e.view), true); assert.equal(e.text(), snapshots[i]); }
});

test('large document edits publish immutable versions without serializing lines until requested', t => {
  const source = '0123456789012345678\r'.repeat(250000);
  const e = editor(source);
  const snapshot = () => e.document.snapshot(e.view.state);
  const original = snapshot();
  const { Text } = require('@codemirror/state');
  const lines = t.mock.method(Text.prototype, 'iterLines');
  for (let i = 0; i < 21; i++) {
    e.edit({ changes: { from: e.view.state.doc.length, insert: 'x' } });
    assert.equal(snapshot().equals(original), false);
  }
  const pendingSave = snapshot();
  e.edit({ changes: { from: e.view.state.doc.length, insert: '!' } });
  const newest = snapshot();
  assert.equal(newest.equals(pendingSave), false);
  assert.equal(lines.mock.callCount(), 0, 'edits and dirty checks did not iterate lines');
  assert.equal(pendingSave.serialize(), source + 'x'.repeat(21));
  assert.equal(newest.serialize(), source + 'x'.repeat(21) + '!');
  const reads = lines.mock.callCount();
  assert.ok(reads > 0);
  assert.equal(e.text(), newest.serialize());
  assert.equal(lines.mock.callCount(), reads, 'unchanged snapshots use their cached string');
  undo(e.view);
  assert.ok(snapshot().equals(pendingSave));
  for (let i = 0; i < 21; i++) undo(e.view);
  assert.ok(snapshot().equals(original));
  assert.equal(lines.mock.callCount(), reads, 'undo to clean needs no serialization');
});

test('dirty comparison checks separator changes even when displayed lines match', () => {
  const e = editor('a\rb\nc\r\n');
  const saved = e.document.snapshot(e.view.state);
  e.edit(e.document.replace(e.view.state, versions.fileVersion('a\nb\rc\r\n')));
  const current = e.document.snapshot(e.view.state);
  assert.equal(current.equals(saved), false);
  const switched = editor(current);
  switched.edit({ changes: { from: 0, insert: 'last' } });
  assert.equal(switched.text(), 'lasta\nb\rc\r\n');
  undo(e.view);
  assert.ok(e.document.snapshot(e.view.state).equals(saved));
  assert.equal(e.text(), 'a\rb\nc\r\n');
});

test('adjacent standalone CR and LF compare clean against one CRLF without changing the displayed lines', () => {
  const e = editor('q\r\nA\rX\nB');
  const snapshot = () => e.document.snapshot(e.view.state);
  e.edit({ changes: { from: 4, to: 5 } });
  const saved = snapshot();
  assert.equal(saved.serialize(), 'q\r\nA\r\nB');
  assert.equal(e.view.state.doc.lines, 4);
  e.edit({ changes: { from: 3, to: 5, insert: '\n' } });
  const current = snapshot();
  assert.ok(current.equals(saved) && saved.equals(current));
  assert.equal(current.serialize(), saved.serialize());
  assert.equal(e.view.state.doc.lines, 3);
  assert.equal(editor(current).view.state.doc.lines, 3);
  undo(e.view);
  assert.equal(e.view.state.doc.lines, 4);
  assert.ok(snapshot().equals(current));
  undo(e.view);
  assert.equal(snapshot().equals(saved), false);
  redo(e.view); redo(e.view);
  assert.ok(snapshot().equals(saved));
  assert.equal(e.view.state.doc.lines, 3);
});

test('mixed line editing, newlines and undo use tree comparisons without serializing', t => {
  const e = editor('q\r\nA\rX\nB\r\n'.repeat(10000));
  const snapshot = () => e.document.snapshot(e.view.state);
  const saved = snapshot();
  const lines = t.mock.method(require('@codemirror/state').Text.prototype, 'iterLines');
  for (const changes of [
    { from: 4, to: 5, insert: 'Y' },
    { from: 4, insert: '\n' },
    { from: 1, to: 2 },
    [{ from: 1, to: 2 }, { from: 7, to: 8, insert: '\n\n' }],
  ]) {
    e.edit({ changes });
    assert.equal(snapshot().equals(saved), false);
    undo(e.view);
    assert.ok(snapshot().equals(saved));
  }
  assert.equal(lines.mock.callCount(), 0);
});
