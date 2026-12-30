'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const ts = require('typescript');
const source = require('node:fs').readFileSync(require.resolve('../src/profile-draft.ts'), 'utf8');
const api = {};
require('node:vm').runInNewContext(ts.transpileModule(source, {
  compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
}).outputText, { exports: api });

const draft = { id: 'device', host: 'host', name: 'unsaved', syncWithSshConfig: true,
  sshConfigAlias: 'my-alias', autoReconnect: false, gpu: { scope: 'mine' }, tunnels: [{ id: 't' }] };

test('test completion and cancellation consume only the newest matching update', () => {
  const pending = api.drawerUpdates();
  pending.queue({ ...draft, host: 'older' });
  assert.equal(pending.take(true, draft), undefined);
  pending.queue({ id: draft.id, host: draft.host, syncWithSshConfig: false });
  const { update, keep } = pending.take(false, draft);
  assert.equal(keep, true);
  assert.equal(update.sshConfigAlias, undefined);
  assert.equal(update.syncWithSshConfig, false);
  for (const field of ['gpu','name','autoReconnect','tunnels']) assert.equal(update[field], draft[field]);
  assert.equal(pending.take(false, draft), undefined);
  pending.queue({ ...draft, username: 'other' });
  assert.equal(pending.take(false, draft).keep, false);
});

test('credential dialog initializes all hops and preserves only unchanged login inputs', () => {
  const profile = { jumpHosts: [{id:'a',host:'one'},{id:'b',host:'two'}] };
  const inputs = api.hopInputs(profile);
  inputs.a.passphrase = 'local';
  inputs.b.password = 'old';
  const next = api.hopInputs({ jumpHosts: [profile.jumpHosts[0],{id:'b',host:'changed'}] }, inputs, profile);
  assert.equal(next.a.passphrase, 'local');
  assert.equal(next.b.password, undefined);
});

test('sameDraftLogin compares every backend login field and normalizes empty arrays and booleans', () => {
  const base = {
    host: 'gpu.example',
    port: 22,
    username: 'alice',
    authType: 'auto',
    keyPath: '',
  };
  assert.equal(api.sameDraftLogin(base, {
    ...base,
    identityFiles: [],
    certificateFiles: [],
    certificateFile: '',
    identityAgent: '',
    identitiesOnly: false,
  }), true);
  for (const patch of [
    { host: 'other.example' },
    { port: 2222 },
    { username: 'bob' },
    { authType: 'password' },
    { keyPath: '/tmp/id_ed25519' },
    { identityFiles: ['/tmp/id_ed25519'] },
    { certificateFiles: ['/tmp/id-cert.pub'] },
    { certificateFile: '/tmp/id-cert.pub' },
    { identityAgent: 'none' },
    { identitiesOnly: true },
  ]) {
    assert.equal(api.sameDraftLogin(base, { ...base, ...patch }), false, JSON.stringify(patch));
  }
  assert.equal(api.sameDraftLogin(undefined, base), false);
});

test('sameRouteLogin compares target and all jump hosts including auth options and order', () => {
  const profile = {
    id: 'p1',
    host: 'target',
    port: 22,
    username: 'alice',
    authType: 'auto',
    keyPath: '',
    jumpHosts: [
      { id: 'h1', host: 'jump1', port: 22, username: 'u1', authType: 'auto', keyPath: '', identityFiles: ['/k1'] },
      { id: 'h2', host: 'jump2', port: 2222, username: 'u2', authType: 'auto', keyPath: '', identitiesOnly: false },
    ],
  };
  assert.equal(api.sameRouteLogin(profile, {
    ...profile,
    name: 'renamed',
    jumpHosts: [
      { ...profile.jumpHosts[0], identityFiles: ['/k1'], certificateFiles: [] },
      { ...profile.jumpHosts[1], identitiesOnly: undefined },
    ],
  }), true);
  assert.equal(api.sameRouteLogin(profile, {
    ...profile,
    jumpHosts: [profile.jumpHosts[0], { ...profile.jumpHosts[1], identitiesOnly: true }],
  }), false);
  assert.equal(api.sameRouteLogin(profile, {
    ...profile,
    jumpHosts: [profile.jumpHosts[1], profile.jumpHosts[0]],
  }), false);
  assert.equal(api.sameRouteLogin(profile, { ...profile, jumpHosts: [profile.jumpHosts[0]] }), false);
});
