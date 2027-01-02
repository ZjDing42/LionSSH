'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const path = require('node:path');
const { createHash, randomBytes } = require('node:crypto');
const { ServiceHarness } = require('./helpers/service-harness.cjs');
const { localSshServer } = require('./helpers/local-ssh.cjs');
const { profile, delay } = require('./helpers/fixtures.cjs');
const hash = bytes => createHash('sha256').update(bytes).digest('hex');
async function fixture(t, options = {}) {
  const root = path.resolve(__dirname, '../test-output'); await fs.mkdir(root, { recursive: true });
  const directory = await fs.mkdtemp(path.join(root, 'files-backend-'));
  const remote = path.join(directory, 'remote'), other = path.join(directory, 'other'), local = path.join(directory, 'local');
  await Promise.all([remote, other].map(r => fs.mkdir(path.join(r, 'home/tester'), { recursive: true }))); await fs.mkdir(local);
  const first = await localSshServer({ ...options, sftpRoot: remote, sftpReadDelay: 6 });
  const second = await localSshServer({ sftpRoot: other });
  const dataDir = path.join(directory, 'data');
  let backend = new ServiceHarness(dataDir);
  t.after(async () => { await backend.stop(); await first.close(); await second.close(); assert.equal(path.dirname(directory), root); await fs.rm(directory, { recursive: true, force: true }); });
  await backend.invoke('initial');
  for (const [id, ssh] of [['alpha', first], ['beta', second]]) {
    await backend.invoke('save-profile', profile(ssh, { id })); const watermark = backend.messages.length;
    await backend.invoke('connect', id, { password: 'test-password' }); await backend.trust(id, true, watermark);
    await backend.state(id, state => state.status === 'connected', 'SFTP connection');
  }
  const call = (action, args = {}) => backend.invoke('files', action, args).catch(error => { error.message = `${action}: ${error.message}; backend ${backend.stderr}`; throw error; });
  const job = async (id, predicate, timeout = 40000) => {
    const end = Date.now() + timeout;
    while (Date.now() < end) { const current = (await call('transfers')).find(t => t.id === id); if (current && predicate(current)) return current; await delay(30); }
    throw Error('Transfer did not reach expected state: ' + JSON.stringify(await call('transfers')));
  };
  const done = id => job(id, t => { if (t.status === 'failed') throw Error(t.error); return t.status === 'completed'; });
  const start = async (sourceId, source, targetId, target) => (await call('transfer', { sources: [{ profileId: sourceId, path: source }], target: { profileId: targetId, path: target } }))[0];
  async function restart(edit) {
    await backend.stop();
    const file = path.join(dataDir, 'transfers.json');
    const saved = JSON.parse(await fs.readFile(file, 'utf8'));
    if (edit) await fs.writeFile(file, JSON.stringify(edit(saved)));
    backend = new ServiceHarness(dataDir);
    await backend.invoke('initial');
    return saved;
  }
  return { call, job, done, start, get backend() { return backend; }, restart, first, second, remote, other, local };
}

async function reconnectAlpha(f, server) {
  await f.backend.invoke('save-profile', profile(server, { id: 'alpha', name: 'Renamed' }));
  const index = f.backend.messages.length;
  await f.backend.invoke('connect', 'alpha', { password: 'test-password' });
  const event = await f.backend.waitFor(messages => messages.slice(index).find(m =>
    m.payload?.profileId === 'alpha' && (m.event === 'lion:host-key' || m.payload.status === 'connected')));
  if (event.event === 'lion:host-key') await f.backend.trust('alpha', true, index);
  await f.backend.state('alpha', state => state.status === 'connected');
}

for (const count of [255, 256, 257]) {
  test(`download queues all ${count} selections before source LSTAT replies and bounds scanning`, { timeout: 90000 }, async t => {
    const held = [];
    const f = await fixture(t, { sftpLstat: (name, reply) => held.push({ name, reply }) });
    const sources = Array.from({ length: count }, (_, i) => ({ profileId: 'alpha', path: '/home/tester/' + i }));
    await Promise.all(sources.map(source => fs.writeFile(path.join(f.remote, source.path), 'content')));
    const target = { profileId: null, path: f.local };
    const ids = await f.call('transfer', { sources, target });
    assert.equal(ids.length, count <= 256 ? count : 2);
    const events = f.backend.messages.filter(m => m.event === 'lion:files');
    assert.deepEqual(events.slice(0, ids.length).map(m => m.payload.status), ids.map(() => 'queued'));
    await f.backend.waitFor(() => held.length >= Math.min(3, ids.length), 'limited concurrent LSTATs');
    assert.equal(held.length, Math.min(3, ids.length));
    // The grouped selection has only two workers. Add independent requests
    // so the same three-slot limit and two replacements are observable.
    if (ids.length === 2) await f.call('transfer', { sources: sources.slice(2, 5), target });
    await f.backend.waitFor(() => held.length >= 3, 'all scan slots occupied');
    const scanning = (await f.call('transfers')).filter(job => job.status === 'scanning');
    assert.equal(scanning.length, 3);
    assert.equal(held.length, 3);
    const [cancelled, paused] = scanning;
    await f.call('control', { id: cancelled.id, action: 'cancel' });
    await f.backend.waitFor(() => held.length >= 4, 'cancellation releases a slot before LSTAT returns');
    await f.job(cancelled.id, job => job.status === 'cancelled');
    await f.call('control', { id: paused.id, action: 'pause' });
    await f.backend.waitFor(() => held.length >= 5, 'pause releases a slot before LSTAT returns');
    await f.job(paused.id, job => job.status === 'paused');
    assert.equal(held.length, 5);
    for (const job of [cancelled, paused]) held.find(request => request.name === job.source.path).reply();
    assert.deepEqual(await fs.readdir(f.local), []);
  });
}

test('an invalid source fails independently after queueing', { timeout: 60000 }, async t => {
  const f = await fixture(t);
  await fs.writeFile(path.join(f.remote, 'home/tester/valid'), 'valid');
  const sources = ['missing', 'valid'].map(name => ({ profileId: 'alpha', path: '/home/tester/' + name }));
  const [bad, good] = await f.call('transfer', { sources, target: { profileId: null, path: f.local } });
  await f.job(bad, job => job.status === 'failed' && job.error.includes('来源已不存在'));
  await f.done(good);
  assert.equal(await fs.readFile(path.join(f.local, 'valid'), 'utf8'), 'valid');
});

test('restored upload and deferred cancellation cleanup stay bound to the original SSH target', { timeout: 120000 }, async t => {
  const f = await fixture(t);
  f.first.setSftpFailure(true);
  const file = path.join(f.local, 'restore');
  await fs.writeFile(file, 'private');
  const id = await f.start(null, file, 'alpha', '/home/tester');
  await f.job(id, task => task.status === 'failed');
  const saved = await f.restart();
  const step = saved.jobs[0].plan.steps[0];
  assert.match(step.part.fileTarget, /^[a-f0-9]{64}$/);
  assert.equal(step.part.fileTarget, saved.jobs[0].target.fileTarget);
  const original = path.join(f.remote, step.part.path);
  const unrelated = path.join(f.other, step.part.path);
  await fs.writeFile(unrelated, 'keep');
  await reconnectAlpha(f, f.second);
  await f.call('control', { id, action: 'retry' });
  await f.job(id, task => task.status === 'paused' && task.error?.includes('SSH 目标已变化'));
  await f.call('control', { id, action: 'cancel' });
  await f.job(id, task => task.status === 'cancelled');
  const cleanup = await f.restart();
  assert.deepEqual(cleanup.pendingCleanup, [step.part]);
  await reconnectAlpha(f, f.second);
  await f.call('list', { profileId: 'alpha', path: '/home/tester' });
  await reconnectAlpha(f, f.first);
  const deadline = Date.now() + 5000;
  while (await fs.stat(original).then(() => true, () => false)) {
    if (Date.now() > deadline) throw Error('Original partial file not removed');
    await delay(50);
  }
  assert.equal(await fs.readFile(unrelated, 'utf8'), 'keep');
});

test('legacy transfers without an SSH target cannot resume or remove a remote partial file', { timeout: 90000 }, async t => {
  const f = await fixture(t);
  f.first.setSftpFailure(true);
  const file = path.join(f.local, 'legacy');
  await fs.writeFile(file, 'private');
  const id = await f.start(null, file, 'alpha', '/home/tester');
  await f.job(id, task => task.status === 'failed');
  const saved = await f.restart(snapshot => {
    snapshot.pendingCleanup = [snapshot.jobs[0].plan.steps[0].part];
    return JSON.parse(JSON.stringify(snapshot, (key, value) => key === 'fileTarget' ? undefined : value));
  });
  const part = path.join(f.remote, saved.jobs[0].plan.steps[0].part.path);
  const blocked = task => task.status === 'paused' && task.error?.includes('无法确认旧任务');
  await f.job(id, blocked);
  f.first.setSftpFailure(false);
  await reconnectAlpha(f, f.first);
  await f.call('control', { id, action: 'resume' });
  await f.job(id, blocked);
  await f.call('control', { id, action: 'cancel' });
  await f.job(id, task => task.status === 'cancelled');
  assert.ok((await fs.stat(part)).isFile());
  assert.deepEqual(await fs.readdir(path.join(f.remote, 'home/tester')), [path.basename(part)]);
});

test('waiting upload, failed download and cross-server copy never retarget after a profile edit', { timeout: 90000 }, async t => {
  const f = await fixture(t);
  const home = '/home/tester';
  const local = path.join(f.local, 'upload');
  await fs.writeFile(local, 'private');
  await fs.writeFile(path.join(f.other, 'home/tester/download'), 'wrong server');
  const download = await f.start('alpha', home + '/download', null, f.local);
  const copy = await f.start('alpha', home + '/copy', 'beta', home);
  await fs.writeFile(path.join(f.remote, 'home/tester/finished'), 'done');
  const dragFiles = names => f.call('transfer', {
    sources: names.map(name => ({ profileId: 'alpha', path: home + '/' + name })),
    target: { profileId: null, path: f.local }, nativeDrop: true,
  });
  const [drag, sibling, finished] = await dragFiles(['drag', 'sibling', 'finished']);
  const [separate] = await dragFiles(['other-drag']);
  await f.done(finished);
  await Promise.all([download, copy, drag, sibling, separate].map(id => f.job(id, job => job.status === 'failed')));
  for (const id of [drag, sibling, separate]) await f.call('control', { id, action: 'pause' });
  f.first.setSftpFailure(true);
  const upload = await f.start(null, local, 'alpha', home);
  await f.job(upload, job => job.status === 'failed');
  await f.backend.invoke('disconnect', 'alpha');
  await f.call('control', { id: upload, action: 'retry' });
  await f.job(upload, job => job.status === 'waiting');
  await reconnectAlpha(f, f.second);
  for (const id of [download, copy]) await f.call('control', { id, action: 'retry' });
  await f.call('control', { id: drag, action: 'resume' });
  for (const id of [drag, sibling]) {
    const expired = await f.job(id, job => job.status === 'paused' && job.requiresNewDrag);
    assert.match(expired.error, /请取消任务后重新拖出/);
  }
  const tasks = await f.call('transfers');
  assert.equal(tasks.find(job => job.id === finished).status, 'completed');
  assert.ok(!tasks.find(job => job.id === separate).requiresNewDrag);
  for (const id of [upload, download, copy]) {
    await f.job(id, job => job.status === 'paused' && job.error?.includes('SSH 目标已变化'));
  }
  assert.deepEqual(await fs.readdir(path.join(f.other, 'home/tester')), ['download']);
  assert.deepEqual((await fs.readdir(f.local)).sort(), ['finished', 'upload']);
  await f.restart();
  const restored = (await f.call('transfers')).find(task => task.id === upload);
  assert.equal(restored.status, 'paused');
  assert.match(restored.error, /SSH 目标已变化/);
  f.first.setSftpFailure(false);
  await reconnectAlpha(f, f.first);
  for (const id of [drag, sibling]) {
    for (const action of ['resume', 'retry']) {
      await assert.rejects(f.call('control', { id, action }), /请取消任务后重新拖出/);
    }
    await f.call('control', { id, action: 'cancel' });
    await f.job(id, job => job.status === 'cancelled');
  }
  await fs.writeFile(path.join(f.remote, 'home/tester/other-drag'), 'separate');
  await f.call('control', { id: separate, action: 'resume' });
  await f.done(separate);
  await f.call('control', { id: upload, action: 'resume' });
  assert.equal((await f.done(upload)).error, null);
  assert.equal(await fs.readFile(path.join(f.remote, 'home/tester/upload'), 'utf8'), 'private');
});

test('three pending conflicts leave unrelated transfers free to run', { timeout: 60000 }, async t => {
  const f = await fixture(t);
  const pending = [];
  for (const name of ['a', 'b', 'c']) {
    await fs.writeFile(path.join(f.remote, 'home/tester', name), name);
    await fs.writeFile(path.join(f.local, name), 'existing');
    const id = await f.start('alpha', '/home/tester/' + name, null, f.local);
    pending.push(await f.job(id, task => task.status === 'conflict'));
  }
  await fs.writeFile(path.join(f.other, 'home/tester/free'), 'ready');
  await f.done(await f.start('beta', '/home/tester/free', null, f.local));
  assert.equal(await fs.readFile(path.join(f.local, 'free'), 'utf8'), 'ready');
  for (const { id, conflictId } of pending) {
    await f.call('control', { id, conflictId, action: 'resolve', decision: 'skip' });
    await f.done(id);
  }
});

test('a large selection is grouped, preserves conflicts and supports pause and retry', { timeout: 90000 }, async t => {
  const f = await fixture(t);
  const target = { profileId: 'alpha', path: '/home/tester' };
  const destination = path.join(f.remote, 'home/tester');
  const names = Array.from({ length: 257 }, (_, i) => 'batch-' + String(i).padStart(3, '0'));
  const sources = names.map(name => ({ profileId: null, path: path.join(f.local, name) }));
  await Promise.all(sources.slice(0, -1).map(({ path: source }, i) =>
    i === 0 || i === 1 ? fs.writeFile(source, 'fresh') : fs.mkdir(source)));
  await fs.writeFile(path.join(destination, names[0]), 'old');
  await fs.writeFile(path.join(destination, names[1]), 'old');
  const ids = await f.call('transfer', { sources, target });
  assert.equal(ids.length, 2);
  const [first, second] = ids;
  const conflict = await f.job(first, task => task.status === 'conflict');
  const failed = await f.job(second, task => task.status === 'failed');
  assert.equal(conflict.sourceCount + failed.sourceCount, 257);
  assert.equal(conflict.currentPath, '/home/tester/' + names[0]);
  assert.ok(conflict.currentSource.endsWith(names[0]));
  assert.ok(conflict.conflictId);
  assert.ok(failed.currentPath.endsWith(names.at(-1)));
  await assert.rejects(f.call('control', { id: first, action: 'resolve', decision: 'overwrite' }));
  await f.call('control', { id: first, conflictId: conflict.conflictId, action: 'resolve', decision: 'skip' });
  const next = await f.job(first, task => task.status === 'conflict' && task.currentPath.endsWith(names[1]));
  assert.ok(next.currentSource.endsWith(names[1]));
  assert.equal(next.currentTarget, next.currentPath);
  assert.notEqual(next.conflictId, conflict.conflictId);
  // An old window cannot authorize overwriting this file or the rest of the batch.
  await assert.rejects(f.call('control', { id: first, conflictId: conflict.conflictId, action: 'resolve', decision: 'overwrite', all: true }));
  await f.call('control', { id: first, conflictId: next.conflictId, action: 'resolve', decision: 'keep' });
  await fs.writeFile(sources.at(-1).path, 'last');
  await f.call('control', { id: second, action: 'retry' });
  await f.call('control', { id: second, action: 'pause' });
  await f.job(second, task => task.status === 'paused');
  await f.call('control', { id: second, action: 'resume' });
  await Promise.all(ids.map(f.done));
  assert.equal(await fs.readFile(path.join(destination, names[0]), 'utf8'), 'old');
  assert.equal(await fs.readFile(path.join(destination, names[1]), 'utf8'), 'old');
  assert.equal(await fs.readFile(path.join(destination, names[1] + ' (1)'), 'utf8'), 'fresh');
  assert.equal(await fs.readFile(path.join(destination, names.at(-1)), 'utf8'), 'last');
  assert.equal((await fs.readdir(destination)).length, 258);
  const repeated = await f.call('transfer', { sources, target });
  for (const id of repeated) {
    await f.job(id, task => task.status === 'conflict');
    await f.call('control', { id, action: 'cancel' });
    await f.job(id, task => task.status === 'cancelled');
  }
});

test('two windows cannot reuse a conflict answer for another source with the same destination', { timeout: 60000 }, async t => {
  const f = await fixture(t);
  const target = { profileId: 'alpha', path: '/home/tester' };
  const destination = path.join(f.remote, 'home/tester/shared.txt');
  await fs.writeFile(destination, 'original');
  const sources = [];
  for (const name of ['first', 'second']) {
    const dir = path.join(f.local, name);
    await fs.mkdir(dir);
    const file = path.join(dir, 'shared.txt');
    await fs.writeFile(file, name);
    sources.push({ profileId: null, path: file });
  }
  const ids = await f.call('transfer', { sources: Array.from({ length: 257 }, (_, i) => sources[i % 2]), target });
  const id = ids[0];
  const first = await f.job(id, task => task.status === 'conflict');
  const answer = { id, action: 'resolve', conflictId: first.conflictId, decision: 'skip' };
  const results = await Promise.allSettled([f.call('control', answer), f.call('control', answer)]);
  assert.equal(results.filter(r => r.status === 'fulfilled').length, 1);
  const second = await f.job(id, task => task.status === 'conflict' && task.conflictId !== first.conflictId);
  assert.equal(first.currentPath, second.currentPath);
  assert.ok(first.currentSource.endsWith(path.join('first', 'shared.txt')));
  assert.ok(second.currentSource.endsWith(path.join('second', 'shared.txt')));
  await assert.rejects(f.call('control', { ...answer, decision: 'overwrite', all: true }));
  await f.call('control', { ...answer, conflictId: second.conflictId, all: true });
  await Promise.all(ids.map(f.done));
  assert.equal(await fs.readFile(destination, 'utf8'), 'original');
});

test('SFTP browse, completions, UTF text editing, safe save and file mutations reuse SSH', { timeout: 60000 }, async t => {
  const f = await fixture(t); const home = path.join(f.remote, 'home/tester');
  await fs.mkdir(path.join(f.remote, 'data1_hdd')); await fs.mkdir(path.join(f.remote, 'data1_ssd'));
  await fs.writeFile(path.join(home, '中文.py'), '\uFEFFprint("hello")\r\n');
  assert.deepEqual(await f.call('complete', { profileId: 'alpha', path: '/data1' }), ['/data1_hdd', '/data1_ssd']);
  assert.equal((await f.call('list', { profileId: 'alpha', path: '.' })).path, '/home/tester');
  const opened = await f.call('read', { profileId: 'alpha', path: '/home/tester/中文.py' });
  assert.equal(opened.encoding, 'utf8bom'); assert.equal(opened.text, 'print("hello")\r\n');
  const saved = await f.call('save', { profileId: 'alpha', path: '/home/tester/中文.py', revision: opened.revision, encoding: opened.encoding, text: 'print("世界")\r\n' });
  assert.equal(await fs.readFile(path.join(home, '中文.py'), 'utf8'), '\uFEFFprint("世界")\r\n');
  await fs.writeFile(path.join(home, '中文.py'), 'external');
  await assert.rejects(f.call('save', { profileId: 'alpha', path: '/home/tester/中文.py', revision: saved.revision, encoding: 'utf8', text: 'overwrite' }), /修改/);
  assert.equal(await fs.readFile(path.join(home, '中文.py'), 'utf8'), 'external');
  await f.call('create', { profileId: 'alpha', path: '/home/tester', name: '新建', directory: true });
  await f.call('create', { profileId: 'alpha', path: '/home/tester/新建', name: "a'$(x).json", directory: false });
  await f.call('rename', { profileId: 'alpha', path: "/home/tester/新建/a'$(x).json", name: 'renamed.json' });
  await assert.rejects(f.call('create', { profileId: 'alpha', path: '/home/tester', name: '../escape', directory: true }), /无效/);
  assert.equal(f.first.stats.authenticated, 1); assert.ok(!f.first.stats.allCommands.some(command => command.includes('renamed.json')));
});

test('text editing accepts 5 MiB UTF-8 and UTF-16 files and rejects larger files without overwriting', { timeout: 120000 }, async t => {
  const f = await fixture(t), home = path.join(f.remote, 'home/tester'), limit = 5 * 1024 * 1024;
  // Control characters require six bytes each in JSON, exceeding the old IPC
  // request cap even though the actual file stays within the editing limit.
  const original = '\u0001'.repeat(limit - 1) + '\n', edited = original.slice(0, -1) + 'x';
  const args = { profileId: 'alpha', path: '/home/tester/limit.txt' };
  await fs.writeFile(path.join(home, 'limit.txt'), original);
  const opened = await f.call('read', args);
  assert.equal(opened.size, limit); assert.equal(opened.text, original);
  const saved = await f.call('save', { ...args, revision: opened.revision, encoding: opened.encoding, text: edited });
  assert.equal(saved.size, limit);
  assert.equal(await fs.readFile(path.join(home, 'limit.txt'), 'utf8'), edited);
  await assert.rejects(f.call('save', { ...args, revision: saved.revision, encoding: 'utf8', text: edited + 'x' }), /5 MiB/);
  assert.equal(await fs.readFile(path.join(home, 'limit.txt'), 'utf8'), edited);
  await fs.writeFile(path.join(home, 'over.txt'), Buffer.alloc(limit + 1, 0x61));
  await assert.rejects(f.call('read', { profileId: 'alpha', path: '/home/tester/over.txt' }), /5 MiB/);

  // A 5 MiB UTF-16 file can exceed 5 MiB when decoded into the UTF-8 request.
  const utf16 = '中'.repeat(limit / 2 - 1), updated = utf16.slice(0, -1) + '文';
  await fs.writeFile(path.join(home, 'utf16.txt'), Buffer.concat([Buffer.from([0xff, 0xfe]), Buffer.from(utf16, 'utf16le')]));
  const unicodeArgs = { profileId: 'alpha', path: '/home/tester/utf16.txt' };
  const unicode = await f.call('read', unicodeArgs);
  assert.equal(unicode.size, limit); assert.equal(unicode.text, utf16);
  await f.call('save', { ...unicodeArgs, revision: unicode.revision, encoding: unicode.encoding, text: updated });
  assert.equal(await fs.readFile(path.join(home, 'utf16.txt'), 'utf16le'), '\uFEFF' + updated);
  await assert.rejects(f.backend.invoke('save-profile', { name: 'x'.repeat(2 * 1024 * 1024) }), /请求内容过长/);
});

test('recursive upload/download, cross-server copy and same-directory keep-both preserve bytes', { timeout: 90000 }, async t => {
  const f = await fixture(t); const source = path.join(f.local, 'bundle'); await fs.mkdir(path.join(source, 'empty'), { recursive: true });
  const bytes = randomBytes(500000); await fs.writeFile(path.join(source, 'data.bin'), bytes); await fs.writeFile(path.join(source, '.hidden'), 'hidden');
  await f.done(await f.start(null, source, 'alpha', '/home/tester'));
  await f.done(await f.start('alpha', '/home/tester/bundle', 'beta', '/home/tester'));
  assert.equal(hash(await fs.readFile(path.join(f.other, 'home/tester/bundle/data.bin'))), hash(bytes));
  const download = path.join(f.local, 'download'); await fs.mkdir(download);
  await f.done(await f.start('alpha', '/home/tester/bundle', null, download));
  assert.equal(hash(await fs.readFile(path.join(download, 'bundle/data.bin'))), hash(bytes));
  assert.equal((await fs.stat(path.join(download, 'bundle/empty'))).isDirectory(), true);
  const duplicate = await f.start('alpha', '/home/tester/bundle', 'alpha', '/home/tester');
  const { conflictId } = await f.job(duplicate, t => t.status === 'conflict');
  await f.call('control', { id: duplicate, conflictId, action: 'resolve', decision: 'keep', all: false }); await f.done(duplicate);
  assert.equal(hash(await fs.readFile(path.join(f.remote, 'home/tester/bundle (1)/data.bin'))), hash(bytes));
});

test('moves refuse collisions and descendants; recursive deletion preserves symlink targets', { timeout: 60000 }, async t => {
  const f = await fixture(t), home = path.join(f.remote, 'home/tester');
  await fs.mkdir(path.join(home, 'A/nested'), { recursive: true }); await fs.mkdir(path.join(home, 'B'));
  await fs.writeFile(path.join(home, 'A/move.txt'), 'move bytes');
  await f.call('move', { profileId: 'alpha', path: '/home/tester/A/move.txt', target: '/home/tester/B' });
  await assert.rejects(fs.stat(path.join(home, 'A/move.txt')), { code: 'ENOENT' });
  assert.equal(await fs.readFile(path.join(home, 'B/move.txt'), 'utf8'), 'move bytes');
  await fs.writeFile(path.join(home, 'A/move.txt'), 'do not overwrite');
  await assert.rejects(f.call('move', { profileId: 'alpha', path: '/home/tester/A/move.txt', target: '/home/tester/B' }), /已经存在/);
  assert.equal(await fs.readFile(path.join(home, 'B/move.txt'), 'utf8'), 'move bytes');
  await assert.rejects(f.call('move', { profileId: 'alpha', path: '/home/tester/A', target: '/home/tester/A/nested' }), /自身或其子目录/);
  await fs.symlink(path.join(home, 'A'), path.join(home, 'alias'), process.platform === 'win32' ? 'junction' : 'dir');
  await assert.rejects(f.call('move', { profileId: 'alpha', path: '/home/tester/A', target: '/home/tester/alias/nested' }), /自身或其子目录/);
  await f.call('delete', { profileId: 'alpha', path: '/home/tester/alias' });
  assert.equal(await fs.readFile(path.join(home, 'A/move.txt'), 'utf8'), 'do not overwrite');
  await f.call('move', { profileId: 'alpha', path: '/home/tester/A', target: '/home/tester/B' });
  assert.equal((await fs.stat(path.join(home, 'B/A/nested'))).isDirectory(), true);
  await f.call('delete', { profileId: 'alpha', path: '/home/tester/B/A' });
  await assert.rejects(fs.stat(path.join(home, 'B/A')), { code: 'ENOENT' });
  assert.equal(await fs.readFile(path.join(home, 'B/move.txt'), 'utf8'), 'move bytes');
  for (const protectedPath of ['/', '/home/tester/..', '/home/tester/.']) await assert.rejects(f.call('delete', { profileId: 'alpha', path: protectedPath }), /无效/);
});

test('pause, reconnect resume and cancellation retain partial bytes without corrupting destinations', { timeout: 120000 }, async t => {
  const f = await fixture(t); const bytes = randomBytes(12 * 1024 * 1024); await fs.writeFile(path.join(f.remote, 'home/tester/large.bin'), bytes);
  const id = await f.start('alpha', '/home/tester/large.bin', null, f.local);
  await f.job(id, t => t.transferred > 262144); await f.call('control', { id, action: 'pause' }); await delay(200);
  const paused = await f.job(id, t => t.status === 'paused'); await delay(300);
  assert.equal((await f.job(id, t => t.status === 'paused')).transferred, paused.transferred);
  await assert.rejects(fs.stat(path.join(f.local, 'large.bin')), { code: 'ENOENT' });
  f.first.disconnectClients(); await f.backend.state('alpha', s => s.status === 'reconnecting', 'disconnected');
  await f.backend.state('alpha', s => s.status === 'connected', 'reconnected');
  await f.call('control', { id, action: 'resume' }); await f.done(id);
  assert.equal(hash(await fs.readFile(path.join(f.local, 'large.bin'))), hash(bytes));
  const next = await f.start('alpha', '/home/tester/large.bin', 'beta', '/home/tester');
  await f.job(next, t => t.transferred > 0); await f.call('control', { id: next, action: 'cancel' }); await f.job(next, t => t.status === 'cancelled');
  assert.deepEqual(await fs.readdir(path.join(f.other, 'home/tester')), []);
});

test('active disconnect resumes, failed writes retry, overwrite is atomic and skipped bytes are not transferred', { timeout: 120000 }, async t => {
  const f = await fixture(t); const resumeBytes = randomBytes(32 * 1024 * 1024), bytes = randomBytes(6 * 1024 * 1024);
  await fs.writeFile(path.join(f.remote, 'home/tester/resume.bin'), resumeBytes);
  const id = await f.start('alpha', '/home/tester/resume.bin', null, f.local);
  await f.job(id, task => task.transferred > 262144);
  f.first.disconnectClients();
  await f.backend.state('alpha', state => state.status === 'reconnecting', 'active disconnect');
  await f.job(id, task => task.status === 'waiting');
  await f.done(id);
  assert.equal(hash(await fs.readFile(path.join(f.local, 'resume.bin'))), hash(resumeBytes));

  await fs.writeFile(path.join(f.local, 'retry.bin'), bytes);
  await fs.writeFile(path.join(f.remote, 'home/tester/retry.bin'), 'original');
  f.first.setSftpFailure(true);
  const retry = await f.start(null, path.join(f.local, 'retry.bin'), 'alpha', '/home/tester');
  const retryPrompt = await f.job(retry, task => task.status === 'conflict');
  await f.call('control', { id: retry, conflictId: retryPrompt.conflictId, action: 'resolve', decision: 'overwrite' });
  await f.job(retry, task => task.status === 'failed');
  assert.equal(await fs.readFile(path.join(f.remote, 'home/tester/retry.bin'), 'utf8'), 'original');
  f.first.setSftpFailure(false);
  await f.call('control', { id: retry, action: 'retry' }); await f.done(retry);
  assert.equal(hash(await fs.readFile(path.join(f.remote, 'home/tester/retry.bin'))), hash(bytes));
  const skip = await f.start(null, path.join(f.local, 'retry.bin'), 'alpha', '/home/tester');
  const skipPrompt = await f.job(skip, task => task.status === 'conflict');
  await f.call('control', { id: skip, conflictId: skipPrompt.conflictId, action: 'resolve', decision: 'skip' });
  const result = await f.done(skip); assert.equal(result.transferred, 0); assert.equal(result.skipped, bytes.length);
});

test('paused transfers release queue slots and every new job is immediately observable', { timeout: 90000 }, async t => {
  const f = await fixture(t), bytes = randomBytes(24 * 1024 * 1024), paused = [];
  for (let i = 0; i < 3; i++) {
    await fs.writeFile(path.join(f.remote, `home/tester/paused-${i}.bin`), bytes);
    const id = await f.start('alpha', `/home/tester/paused-${i}.bin`, null, f.local);
    await f.job(id, task => task.transferred > 0); await f.call('control', { id, action: 'pause' }); paused.push(id);
  }
  await fs.writeFile(path.join(f.remote, 'home/tester/next.txt'), 'next');
  const watermark = f.backend.messages.length;
  const next = await f.start('alpha', '/home/tester/next.txt', null, f.local);
  await f.done(next);
  assert.ok(f.backend.messages.slice(watermark).some(message => message.event === 'lion:files' && message.payload.id === next && message.payload.status === 'queued'));
  assert.equal(await fs.readFile(path.join(f.local, 'next.txt'), 'utf8'), 'next');
  for (const id of paused) { await f.call('control', { id, action: 'cancel' }); await f.job(id, task => task.status === 'cancelled'); }
});

test('paused and mid-upload transfers persist across app restarts as paused and resume or cancel cleanly', { timeout: 120000 }, async t => {
  const root = path.resolve(__dirname, '../test-output'); await fs.mkdir(root, { recursive: true });
  const directory = await fs.mkdtemp(path.join(root, 'files-restart-'));
  const remote = path.join(directory, 'remote'), local = path.join(directory, 'local'), dataDir = path.join(directory, 'data');
  await fs.mkdir(path.join(remote, 'home/tester'), { recursive: true }); await fs.mkdir(local);
  const ssh = await localSshServer({ sftpRoot: remote, sftpWriteDelay: 60 });
  let backend = new ServiceHarness(dataDir);
  t.after(async () => { await backend.stop().catch(() => {}); await ssh.close(); assert.equal(path.dirname(directory), root); await fs.rm(directory, { recursive: true, force: true }); });

  const bytesA = randomBytes(16 * 1024 * 1024), bytesB = randomBytes(24 * 1024 * 1024), bytesC = randomBytes(16 * 1024 * 1024);
  await fs.writeFile(path.join(local, 'paused-upload.bin'), bytesA);
  await fs.writeFile(path.join(local, 'running-upload.bin'), bytesB);
  await fs.writeFile(path.join(local, 'cancelled-after-restart.bin'), bytesC);

  await backend.invoke('initial');
  await backend.invoke('save-profile', profile(ssh, { id: 'alpha' }));
  const connectAll = async b => {
    const watermark = b.messages.length;
    await b.invoke('connect', 'alpha', { password: 'test-password' });
    await b.trust('alpha', true, watermark).catch(() => {});
    await b.state('alpha', state => state.status === 'connected', 'SFTP connection');
  };
  await connectAll(backend);

  const waitJob = async (b, id, predicate, timeout = 30000) => {
    const end = Date.now() + timeout;
    while (Date.now() < end) {
      const current = (await b.invoke('files', 'transfers', {})).find(item => item.id === id);
      if (current && predicate(current)) return current;
      await delay(10);
    }
    throw Error('Transfer did not reach state: ' + JSON.stringify(await b.invoke('files', 'transfers', {})));
  };

  const idPaused = (await backend.invoke('files', 'transfer', { sources: [{ profileId: null, path: path.join(local, 'paused-upload.bin') }], target: { profileId: 'alpha', path: '/home/tester' } }))[0];
  await waitJob(backend, idPaused, task => task.transferred > 262144);
  await backend.invoke('files', 'control', { id: idPaused, action: 'pause' });
  const pausedBeforeStop = await waitJob(backend, idPaused, task => task.status === 'paused');

  const idCancel = (await backend.invoke('files', 'transfer', { sources: [{ profileId: null, path: path.join(local, 'cancelled-after-restart.bin') }], target: { profileId: 'alpha', path: '/home/tester' } }))[0];
  await waitJob(backend, idCancel, task => task.transferred > 262144);
  await backend.invoke('files', 'control', { id: idCancel, action: 'pause' });
  await waitJob(backend, idCancel, task => task.status === 'paused');

  const idRunning = (await backend.invoke('files', 'transfer', { sources: [{ profileId: null, path: path.join(local, 'running-upload.bin') }], target: { profileId: 'alpha', path: '/home/tester' } }))[0];
  await waitJob(backend, idRunning, task => task.transferred > 262144);

  // Stop without resuming any job: every active/paused job stays paused and preserves its .part file.
  await backend.stop();
  const remoteParts = (await fs.readdir(path.join(remote, 'home/tester'))).filter(name => name.startsWith('.lion-') && name.endsWith('.part'));
  assert.equal(remoteParts.length, 3);

  // Restart on the same dataDir before connecting: restored jobs appear as paused immediately.
  backend = new ServiceHarness(dataDir);
  await backend.invoke('initial');
  const restored = await backend.invoke('files', 'transfers', {});
  assert.equal(restored.length, 3);
  for (const id of [idPaused, idRunning, idCancel]) {
    const job = restored.find(item => item.id === id);
    assert.ok(job, `restored job ${id}`);
    assert.equal(job.status, 'paused');
    assert.ok(job.transferred >= 262144);
  }
  const restoredPaused = restored.find(item => item.id === idPaused);
  assert.ok(restoredPaused.transferred >= pausedBeforeStop.transferred && restoredPaused.transferred < bytesA.length);

  await connectAll(backend);
  await backend.invoke('files', 'control', { id: idCancel, action: 'cancel' });
  await waitJob(backend, idCancel, task => task.status === 'cancelled');
  await backend.invoke('files', 'control', { id: idCancel, action: 'dismiss' });

  for (const id of [idPaused, idRunning]) {
    await backend.invoke('files', 'control', { id, action: 'resume' });
    await waitJob(backend, id, task => { if (task.status === 'failed') throw Error(task.error); return task.status === 'completed'; });
    await backend.invoke('files', 'control', { id, action: 'dismiss' });
  }
  assert.equal(hash(await fs.readFile(path.join(remote, 'home/tester/paused-upload.bin'))), hash(bytesA));
  assert.equal(hash(await fs.readFile(path.join(remote, 'home/tester/running-upload.bin'))), hash(bytesB));
  assert.equal((await fs.readdir(path.join(remote, 'home/tester'))).filter(name => name.endsWith('.part')).length, 0);
  await assert.rejects(fs.stat(path.join(dataDir, 'transfers.json')), { code: 'ENOENT' });
});

test('faults: mid-pipeline write failure truncates cleanly, lost rename reply reconciles, offline cancel cleans on reconnect, and >16 MiB resume reads bounded bytes', { timeout: 180000 }, async t => {
  const root = path.resolve(__dirname, '../test-output'); await fs.mkdir(root, { recursive: true });
  const directory = await fs.mkdtemp(path.join(root, 'files-faults-'));
  const remote = path.join(directory, 'remote'), local = path.join(directory, 'local'), dataDir = path.join(directory, 'data');
  await fs.mkdir(path.join(remote, 'home/tester'), { recursive: true }); await fs.mkdir(local);
  const ssh = await localSshServer({ sftpRoot: remote, sftpWriteDelay: 35 });
  let backend = new ServiceHarness(dataDir);
  t.after(async () => { await backend.stop().catch(() => {}); await ssh.close(); assert.equal(path.dirname(directory), root); await fs.rm(directory, { recursive: true, force: true }); });

  const connect = async b => {
    const watermark = b.messages.length;
    await b.invoke('connect', 'alpha', { password: 'test-password' });
    await b.trust('alpha', true, watermark).catch(() => {});
    await b.state('alpha', state => state.status === 'connected', 'SFTP connection');
  };
  const waitJob = async (b, id, predicate, timeout = 40000) => {
    const end = Date.now() + timeout;
    while (Date.now() < end) {
      const current = (await b.invoke('files', 'transfers', {})).find(item => item.id === id);
      if (current && predicate(current)) return current;
      await delay(10);
    }
    throw Error('Transfer did not reach state: ' + JSON.stringify(await b.invoke('files', 'transfers', {})));
  };

  await backend.invoke('initial');
  await backend.invoke('save-profile', profile(ssh, { id: 'alpha' }));
  await connect(backend);

  // 1. Single mid-pipeline write failure truncates back to contiguous ACKed offset (zero holes) and retries cleanly.
  const holeBytes = randomBytes(4 * 1024 * 1024);
  await fs.writeFile(path.join(local, 'hole-check.bin'), holeBytes);
  ssh.setFailWriteOnceAtOffset(1024 * 1024);
  const holeId = (await backend.invoke('files', 'transfer', { sources: [{ profileId: null, path: path.join(local, 'hole-check.bin') }], target: { profileId: 'alpha', path: '/home/tester' } }))[0];
  const failedHole = await waitJob(backend, holeId, task => task.status === 'failed');
  assert.ok(failedHole.transferred <= 1024 * 1024);
  const holeParts = (await fs.readdir(path.join(remote, 'home/tester'))).filter(n => n.endsWith('.part'));
  assert.equal(holeParts.length, 1);
  const partStat = await fs.stat(path.join(remote, 'home/tester', holeParts[0]));
  assert.ok(partStat.size <= 1024 * 1024, `expected error path to truncate .part <= 1 MiB, got ${partStat.size}`);
  await backend.invoke('files', 'control', { id: holeId, action: 'retry' });
  await waitJob(backend, holeId, task => { if (task.status === 'failed') throw Error(task.error); return task.status === 'completed'; });
  await backend.invoke('files', 'control', { id: holeId, action: 'dismiss' });
  assert.equal(hash(await fs.readFile(path.join(remote, 'home/tester/hole-check.bin'))), hash(holeBytes));

  // 2. Lost rename reply reconciles via finalizing flag on retry without failing for missing .part.
  const renameBytes = randomBytes(512 * 1024);
  await fs.writeFile(path.join(local, 'lost-rename.bin'), renameBytes);
  ssh.setDropRenameReplyOnce(true);
  const renameId = (await backend.invoke('files', 'transfer', { sources: [{ profileId: null, path: path.join(local, 'lost-rename.bin') }], target: { profileId: 'alpha', path: '/home/tester' } }))[0];
  await waitJob(backend, renameId, task => task.status === 'failed');
  await backend.invoke('files', 'control', { id: renameId, action: 'retry' });
  await waitJob(backend, renameId, task => { if (task.status === 'failed') throw Error(task.error); return task.status === 'completed'; });
  await backend.invoke('files', 'control', { id: renameId, action: 'dismiss' });
  assert.equal(hash(await fs.readFile(path.join(remote, 'home/tester/lost-rename.bin'))), hash(renameBytes));

  // 3. >16 MiB sampled verification reads <= 6 MiB over SSH (no 16 MiB/window read-ahead amplification).
  const largeBytes = randomBytes(32 * 1024 * 1024);
  await fs.writeFile(path.join(local, 'large-sampled.bin'), largeBytes);
  const largeId = (await backend.invoke('files', 'transfer', { sources: [{ profileId: null, path: path.join(local, 'large-sampled.bin') }], target: { profileId: 'alpha', path: '/home/tester' } }))[0];
  await waitJob(backend, largeId, task => task.transferred >= 17 * 1024 * 1024);
  await backend.invoke('files', 'control', { id: largeId, action: 'pause' });
  const pausedLarge = await waitJob(backend, largeId, task => task.status === 'paused');
  assert.ok(pausedLarge.transferred > 16 * 1024 * 1024 && pausedLarge.transferred < largeBytes.length, `expected mid-stream pause after 16 MiB, got ${pausedLarge.transferred}`);
  const readIdxBefore = ssh.stats.sftp.reads.length;
  ssh.setSftpMaxReadLen(4096);
  await backend.invoke('files', 'control', { id: largeId, action: 'resume' });
  await waitJob(backend, largeId, task => { if (task.status === 'failed') throw Error(task.error); return task.status === 'completed'; });
  ssh.setSftpMaxReadLen(null);
  const verifyReadsBytes = ssh.stats.sftp.reads.slice(readIdxBefore).reduce((sum, entry) => sum + entry.count, 0);
  assert.ok(verifyReadsBytes > 0 && verifyReadsBytes <= 6 * 1024 * 1024, `expected <= 6 MiB sampled reads, got ${verifyReadsBytes}`);
  await backend.invoke('files', 'control', { id: largeId, action: 'dismiss' });
  assert.equal(hash(await fs.readFile(path.join(remote, 'home/tester/large-sampled.bin'))), hash(largeBytes));

  // 4. Offline cancellation of a restored paused job persists pending cleanup and deletes remote .part on reconnect.
  const offlineBytes = randomBytes(12 * 1024 * 1024);
  await fs.writeFile(path.join(local, 'offline-cancel.bin'), offlineBytes);
  const offlineId = (await backend.invoke('files', 'transfer', { sources: [{ profileId: null, path: path.join(local, 'offline-cancel.bin') }], target: { profileId: 'alpha', path: '/home/tester' } }))[0];
  await waitJob(backend, offlineId, task => task.transferred > 262144);
  await backend.stop();
  assert.equal((await fs.readdir(path.join(remote, 'home/tester'))).filter(n => n.endsWith('.part')).length, 1);

  backend = new ServiceHarness(dataDir);
  await backend.invoke('initial');
  await backend.invoke('files', 'control', { id: offlineId, action: 'cancel' });
  await waitJob(backend, offlineId, task => task.status === 'cancelled');
  await backend.invoke('files', 'control', { id: offlineId, action: 'dismiss' });
  // Still 1 .part on remote while offline; transfers.json stays until cleanup finishes after reconnect.
  assert.equal((await fs.readdir(path.join(remote, 'home/tester'))).filter(n => n.endsWith('.part')).length, 1);
  assert.ok((await fs.stat(path.join(dataDir, 'transfers.json'))).isFile());

  await connect(backend);
  const cleanDeadline = Date.now() + 10000;
  while ((await fs.readdir(path.join(remote, 'home/tester'))).some(n => n.endsWith('.part'))) {
    if (Date.now() > cleanDeadline) throw Error('Offline cancelled .part was not cleaned after reconnect');
    await delay(50);
  }
  const fileDeadline = Date.now() + 5000;
  while (await fs.stat(path.join(dataDir, 'transfers.json')).then(() => true, () => false)) {
    if (Date.now() > fileDeadline) throw Error('transfers.json was not removed after pending cleanup');
    await delay(50);
  }
});

test('file revisions survive reconnect but never apply to an identical file on a different SSH target', { timeout: 60000 }, async t => {
  const f = await fixture(t);
  const args = { profileId: 'alpha', path: '/home/tester/draft.txt' };
  const original = path.join(f.remote, 'home/tester/draft.txt');
  const other = path.join(f.other, 'home/tester/draft.txt');
  await fs.writeFile(original, 'original');
  await fs.writeFile(other, 'original');
  const opened = await f.call('read', args);
  const save = (revision, profileId = 'alpha') => f.call('save', {
    ...args, profileId, revision, encoding: opened.encoding, text: 'edited',
  });
  await assert.rejects(save(opened.revision, 'beta'), /SSH 目标/);
  await assert.rejects(save(hash('original')), /SSH 目标/);
  const replacement = await localSshServer({ sftpRoot: f.other });
  t.after(() => replacement.close());
  await reconnectAlpha(f, replacement);
  await assert.rejects(save(opened.revision), /SSH 目标/);
  assert.equal(await fs.readFile(other, 'utf8'), 'original');
  await reconnectAlpha(f, f.first);
  const saved = await save(opened.revision);
  assert.equal(await fs.readFile(original, 'utf8'), 'edited');
  assert.equal((await f.call('read', args)).revision, saved.revision);
});
