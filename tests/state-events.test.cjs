'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const fs = require('node:fs/promises');
const { readFileSync } = require('node:fs');
const ts = require('typescript');
const vm = require('node:vm');
const { localSshServer } = require('./helpers/local-ssh.cjs');
const { ServiceHarness } = require('./helpers/service-harness.cjs');
const { queueCommand, mineQueue, allQueue } = require('./helpers/slurm-output.cjs');
const { profile } = require('./helpers/fixtures.cjs');

function loadModule(name, context = {}) {
  const filename = path.resolve(__dirname, '../src/', name);
  const { outputText } = ts.transpileModule(readFileSync(filename, 'utf8'), {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
  });
  const exports = {};
  vm.runInNewContext(outputText, { exports, clearTimeout, setTimeout, ...context }, { filename });
  return exports;
}
const stateEvents = loadModule('state-events.ts');
const { createStateStream } = stateEvents;
const state = (profileId, revision) => ({
  profileId, revision, status: 'connected', gpu: { status: 'ready', cards: [], error: 'old' },
  slurm: { status: 'ready', jobs: [{ id: '200' }], nextPollAt: 20 },
  storage: { status: 'ready', nextPollAt: 40 }, tunnels: [], events: [],
});
const packet = (profileId, baseRevision, revision, changes) => ({ profileId, baseRevision, revision, changes });
const tick = () => new Promise(resolve => setImmediate(resolve));

test('state stream replaces only changed modules and rejects stale snapshots and deltas', async () => {
  let receive;
  const updates = [];
  const stream = createStateStream(callback => { receive = callback; return () => {}; }, async () => assert.fail('unneeded recovery'));
  const stop = stream.subscribe(s => updates.push(s));
  const first = state('a', 5);
  receive(first);
  assert.equal(stream.initialize([state('a', 3), state('b', 0)])[0], first);
  const gpu = { status: 'ready', cards: [{ index: 0 }] };
  receive(packet('a', 5, 8, { gpu }));
  const second = updates.at(-1);
  assert.equal(second.slurm, first.slurm);
  assert.equal(second.gpu, gpu);
  assert.equal(second.gpu.error, undefined, 'absent fields must not persist');
  receive(packet('a', 5, 7, { status: 'error' }));
  receive(state('a', 6));
  assert.equal(updates.length, 2);
  receive({ ...packet('a', 8, 10, { status: 'disconnected' }), resetPolling: true });
  const disconnected = updates.at(-1);
  for (const key of ['slurm', 'storage', 'gpu']) {
    assert.equal(disconnected[key].status, 'unknown');
    assert.equal(disconnected[key].nextPollAt, null);
    assert.equal(second[key].status, 'ready', 'older state must stay intact');
  }
  assert.equal(disconnected.slurm.jobs, first.slurm.jobs);
  receive(packet('b', 0, 11, { events: [{ message: 'connected' }] }));
  assert.equal(updates.at(-1).profileId, 'b');
  stop();
});

test('unversioned full events outrank a late startup snapshot and keep updating', () => {
  let receive;
  const updates = [];
  const stream = createStateStream(cb => { receive = cb; return () => {}; }, async () => null);
  const stop = stream.subscribe(s => updates.push(s));
  const live = state('a', undefined);
  receive(live);
  assert.equal(stream.initialize([{ ...live, status: 'disconnected' }])[0], live);
  receive({ ...live, status: 'error' });
  assert.equal(updates.at(-1).status, 'error');
  stop();
});

test('lost and out-of-order state deltas coalesce recovery and cannot resurrect removed devices', async () => {
  const reads = [], updates = [];
  let receive;
  const stream = createStateStream(cb => { receive = cb; return () => {}; },
    id => new Promise(resolve => reads.push({ id, resolve })));
  const stop = stream.subscribe(s => updates.push(s));
  receive(packet('a', 9, 10, { status: 'error' }));
  stream.initialize([state('a', 6)]);
  receive(packet('a', 10, 11, { status: 'connected' }));
  assert.equal(reads.length, 1);
  assert.equal(reads[0].id, 'a');
  reads[0].resolve(state('a', 10));
  await tick();
  assert.equal(reads.length, 2, 'second gap during first request needs a fresher snapshot');
  receive(state('a', 13));
  reads[1].resolve(state('a', 12));
  await tick();
  assert.equal(updates.at(-1).revision, 13);
  receive(packet('a', 16, 17, { status: 'error' }));
  stream.forget('a');
  reads[2].resolve(state('a', 17));
  await tick();
  assert.equal(updates.at(-1).revision, 13);
  receive(state('a', 19));
  assert.equal(updates.at(-1).revision, 19);
  stream.refresh();
  stop();
  reads[3].resolve(state('a', 20));
  await tick();
  assert.equal(updates.at(-1).revision, 19);
});

test('Tauri state adapter uses isolated read-only recovery when a detached window regains focus', async () => {
  const window = new EventTarget();
  const invokes = [];
  let emit;
  const native = {
    isTauri: () => true,
    getCurrentWebviewWindow: () => ({
      label: 'detached-files-1',
      listen: async (channel, callback) => {
        assert.equal(channel, 'lion:state');
        emit = payload => callback({ payload });
        return () => {};
      },
    }),
    invoke: async (name, { method, args }) => {
      invokes.push(method);
      assert.equal(name, 'lion_request');
      if (method === 'initial') return { states: [state('a', 1)] };
      assert.equal(method, 'detached-state-snapshot');
      assert.equal(args[0], 'a');
      return { ...state('a', 12), status: 'disconnected' };
    },
  };
  const { api } = loadModule('api.ts', { window, require: name => name === './state-events' ? stateEvents : native });
  const updates = [];
  const stop = api.onState(s => updates.push(s));
  const initial = await api.getInitial();
  assert.equal(initial.states[0].revision, 1);
  emit(state('a', 8));
  assert.equal(updates.at(-1).revision, 8);
  window.dispatchEvent(new Event('focus'));
  await new Promise(resolve => setTimeout(resolve, 300));
  assert.equal(updates.at(-1).status, 'disconnected');
  stop();
  window.dispatchEvent(new Event('focus'));
  assert.deepEqual(invokes, ['initial', 'detached-state-snapshot']);
});

test('main window debounces return checks and retrieves only missed profiles', async () => {
  const window = new EventTarget();
  const requests = [], updates = [];
  const native = {
    isTauri: () => true,
    getCurrentWebviewWindow: () => ({ label: 'main', listen: async () => () => {} }),
    invoke: async (_name, { method, args }) => {
      if (method === 'initial') return { states: [state('a', 2), state('b', 9)] };
      assert.equal(method, 'state-snapshot');
      requests.push(args[0]);
      if (args.length === 0) return { a: 2, b: 10, newDevice: 0 };
      return state(args[0], args[0] === 'newDevice' ? 0 : 10);
    },
  };
  const { api } = loadModule('api.ts', { window, require: name => name === './state-events' ? stateEvents : native });
  const stop = api.onState(s => updates.push(s));
  await api.getInitial();
  for (let i = 0; i < 5; i++) window.dispatchEvent(new Event('focus'));
  await new Promise(resolve => setTimeout(resolve, 300));
  assert.deepEqual(requests, [undefined, 'b', 'newDevice']);
  assert.equal(updates.length, 2);
  assert.equal(updates[0].revision, 10);
  assert.equal(updates[1].profileId, 'newDevice');
  stop();
});

test('Slurm patches preserve older rows and recover a missing or mismatched job revision', async () => {
  let receive, latest;
  const first = state('q', 1);
  first.slurm.scope = 'mine';
  first.slurm.jobs = [{ id: '1', user: 'a' }, { id: '2', user: 'b' }];
  const restored = { ...first, revision: 5 };
  const stream = createStateStream(cb => { receive = cb; return () => {}; }, async () => restored);
  const stop = stream.subscribe(value => { latest = value; });
  receive(first);
  const indices = { scope: 'mine', updates: [{ index: 0, id: '1', user: 'a', cluster: null, gpuIndices: [5] }] };
  receive({ ...packet('q', 1, 2, {}), slurmIndices: indices });
  assert.deepEqual(latest.slurm.jobs[0].gpuIndices, [5]);
  assert.equal(first.slurm.jobs[0].gpuIndices, undefined);
  assert.equal(latest.slurm.jobs[1], first.slurm.jobs[1]);
  receive({ ...packet('q', 2, 3, {}), slurmIndices: { ...indices, scope: 'all' } });
  receive({ ...packet('q', 4, 5, {}), slurmIndices: indices });
  await tick();
  assert.equal(latest, restored);
  stop();
});

test('desktop state packets keep 1000 unchanged Slurm jobs out of GPU and queue refreshes and match reconnect snapshots',
  { timeout: 60_000 }, async t => {
    const output = path.resolve(__dirname, '../test-output');
    await fs.mkdir(output, { recursive: true });
    const dir = await fs.mkdtemp(path.join(output, 'state-events-'));
    const queue = mineQueue.split('\n')[0] + '\n' + Array.from({ length: 1000 }, (_, i) =>
      '1|' + (5000 + i) + '|gpu|user' + (i % 80) + '|PD|0:00|1|(Resources)|training_' + i + '\n').join('');
    let all = queue;
    let queriesWithIndices = 0;
    const ssh = await localSshServer({
      squeueResponse: c => c === queueCommand ? all : mineQueue,
      squeueGpuResponse: () => {
        const index = ++queriesWithIndices;
        return { delayMs: index === 2 || index === 3 ? 2000 : 0,
          stdout: JSON.stringify({ jobs: [{ job_id: 4201, user_name: 'tester', gres_detail: ['gpu:1(IDX:' + index + ')'] }] }) };
      },
      computeRows: '\n',
    });
    const backend = new ServiceHarness(dir, { env: { LION_TEST_STATE_PATCHES: '1', LION_STORAGE_DISABLED: '1' } });
    t.after(async () => {
      try { await backend.stop(); } finally { await ssh.close(); }
      assert.equal(path.dirname(dir), output);
      await fs.rm(dir, { recursive: true, force: true });
    });
    let receive, latest, cursor = 0;
    const updates = [], recoveries = [];
    const stream = createStateStream(cb => { receive = cb; return () => {}; }, async id => {
      recoveries.push(id);
      return backend.invoke('state-snapshot', id);
    });
    const stop = stream.subscribe(s => { latest = s; updates.push(s); });
    function flush() {
      const packets = backend.messages.slice(cursor).filter(m => m.event === 'lion:state').map(m => m.payload);
      cursor = backend.messages.length;
      for (const value of packets) receive(value);
      return packets;
    }
    const ready = async () => backend.waitFor(() => {
      flush();
      return latest?.status === 'connected' && latest.slurm.status === 'ready' && latest.gpu.status === 'ready';
    }, 'initial monitor samples');
    const profileId = 'q';
    stream.initialize((await backend.invoke('initial')).states);
    await backend.invoke('save-profile', profile(ssh, {
      id: profileId, autoReconnect: false,
      gpu: { scope: 'all', enabled: true, intervalSec: 300, idleUtil: 5, idleMemoryMiB: 512, stableSamples: 1 },
    }));
    await backend.invoke('connect', profileId, { password: 'test-password' });
    await backend.trust(profileId);
    await ready();
    await backend.waitFor(() => { flush(); return latest.slurm.jobs[0]?.gpuIndices?.[0] === 1; });
    await backend.invoke('set-slurm-scope', profileId, 'all');
    await backend.waitFor(() => {
      flush();
      return latest.slurm.jobs.length === 1000 && latest.slurm.status === 'ready' && latest.gpu.status === 'ready';
    }, '1000 queued jobs');
    const jobs = latest.slurm.jobs;
    const queries = ssh.stats.slurmCommands.length;
    for (let i = 0; i < 3; i++) {
      const before = updates.length;
      await backend.invoke('refresh-gpu', profileId);
      const packets = flush();
      assert.deepEqual(packets.map(p => p.changes?.gpu?.status), ['loading', 'ready']);
      for (const p of packets) assert.deepEqual(Object.keys(p.changes), ['gpu']);
      const bytes = packets => packets.reduce((sum, p) => sum + Buffer.byteLength(JSON.stringify(p)), 0);
      const sent = bytes(packets), full = bytes(updates.slice(before));
      t.diagnostic('GPU refresh JSON payload bytes ' + sent + ', equivalent full snapshots ' + full);
      assert(sent < full / 50);
      assert.equal(latest.slurm.jobs, jobs);
    }
    assert.equal(ssh.stats.slurmCommands.length, queries);
    await backend.invoke('refresh-slurm', profileId);
    const repeated = flush();
    assert.deepEqual(repeated.map(p => p.slurmMeta?.status), ['loading', 'ready']);
    t.diagnostic('Unchanged 1000-job Slurm refresh JSON bytes ' + Buffer.byteLength(JSON.stringify(repeated)));
    assert.ok(JSON.stringify(repeated).length < 2000);
    assert.equal(latest.slurm.jobs, jobs);
    assert.deepEqual(structuredClone(latest), await backend.invoke('state-snapshot', profileId));
    assert.deepEqual(await backend.invoke('state-snapshot'), { [profileId]: latest.revision });
    const detached = await backend.invoke('detached-state-snapshot', profileId);
    assert.equal(detached.status, latest.status);
    assert.equal(detached.revision, latest.revision);
    assert.equal(detached.slurm, undefined);
    assert.equal(await backend.invoke('state-snapshot', 'absent'), null);
    all = allQueue;
    const refresh = backend.invoke('refresh-slurm', profileId);
    await backend.waitFor(() => queriesWithIndices === 2, 'delayed all-scope GRES');
    await backend.waitFor(() => {
      flush();
      return latest.slurm.status === 'ready' && latest.slurm.jobs.length === 3;
    }, 'primary queue before GRES', 1000);
    assert.equal(latest.slurm.jobs[0].gpuIndices, undefined);
    const change = backend.invoke('set-slurm-scope', profileId, 'mine');
    await backend.waitFor(() => queriesWithIndices === 3, 'scope change before older GRES', 1000);
    const next = backend.invoke('refresh-slurm', profileId);
    let indices;
    await backend.waitFor(() => {
      indices ||= flush().find(p => p.slurmIndices);
      return indices;
    }, 'same-scope refresh supersedes delayed GRES', 1000);
    await Promise.all([refresh, change, next]);
    assert.equal(indices.slurmIndices.updates.length, 1);
    assert.equal(indices.changes.slurm, undefined);
    await new Promise(resolve => setTimeout(resolve, 2100));
    assert.ok(!flush().some(p => p.slurmIndices), 'stale queries must not patch the new queue');
    assert.equal(latest.slurm.scope, 'mine');
    assert.deepEqual(latest.slurm.jobs[0].gpuIndices, [4]);
    await backend.invoke('refresh-slurm', profileId);
    const before = updates.length;
    const same = flush();
    assert.deepEqual(same.slice(0, 2).map(p => p.slurmMeta?.status), ['loading', 'ready']);
    assert.equal(updates[before + 1].slurm.jobs[0].gpuIndices, undefined);
    await backend.waitFor(() => { flush(); return latest.slurm.jobs[0]?.gpuIndices?.[0] === 5; });
    assert.deepEqual(structuredClone(latest), await backend.invoke('state-snapshot', profileId));
    await backend.invoke('disconnect', profileId);
    flush();
    assert.equal(latest.status, 'disconnected');
    assert.deepEqual(structuredClone(latest), await backend.invoke('state-snapshot', profileId));
    await backend.invoke('connect', profileId, { password: 'test-password' });
    await ready();
    await backend.waitFor(() => { flush(); return latest.slurm.jobs[0]?.gpuIndices?.[0] === 6; });
    assert.deepEqual(structuredClone(latest), await backend.invoke('state-snapshot', profileId));
    assert.deepEqual(recoveries, []);
    stop();
  });
