'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const path = require('node:path');
const { ServiceHarness } = require('./helpers/service-harness.cjs');
const { localSshServer } = require('./helpers/local-ssh.cjs');
const { profile, delay } = require('./helpers/fixtures.cjs');

async function fixture(t, sftpHandleStart) {
  const root = path.resolve(__dirname, '../test-output');
  await fs.mkdir(root, { recursive: true });
  const directory = await fs.mkdtemp(path.join(root, 'sftp-handles-'));
  const remote = path.join(directory, 'remote');
  const home = path.join(remote, 'home/tester');
  const local = path.join(directory, 'local');
  await fs.mkdir(home, { recursive: true });
  await fs.mkdir(local);
  const ssh = await localSshServer({ sftpRoot: remote, sftpHandleStart });
  const backend = new ServiceHarness(path.join(directory, 'data'));
  t.after(async () => {
    await backend.stop();
    await ssh.close();
    assert.equal(path.dirname(directory), root);
    await fs.rm(directory, { recursive: true, force: true });
  });
  await backend.invoke('initial');
  await backend.invoke('save-profile', profile(ssh, { id: 'alpha' }));
  const watermark = backend.messages.length;
  await backend.invoke('connect', 'alpha', { password: 'test-password' });
  await backend.trust('alpha', true, watermark);
  await backend.state('alpha', state => state.status === 'connected', 'SFTP connection');
  const call = (action, args = {}) => backend.invoke('files', action, args);
  const transfer = async (sources, target) => {
    const ids = await call('transfer', { sources, target });
    assert.ok(ids.length);
    for (;;) {
      const tasks = (await call('transfers')).filter(job => ids.includes(job.id));
      for (const job of tasks) assert.notEqual(job.status, 'failed', job.error);
      if (tasks.length === ids.length && tasks.every(job => job.status === 'completed')) return;
      await delay(30);
    }
  };
  return { home, local, call, transfer, stats: ssh.stats };
}

const server = { profileId: 'alpha', path: '/home/tester' };
test('non-UTF-8 directory and file handles survive listing, download, upload and close', { timeout: 45000 }, async t => {
  // Each SFTP channel starts at 00 00 00 80, even for a single file.
  const { home, local, call, transfer, stats } = await fixture(t, 0x7f);
  const name = '数据-λ-🌍.txt';
  await fs.writeFile(path.join(home, name), '你好');
  const listing = await call('list', server);
  assert.deepEqual(listing.entries.map(entry => entry.name), [name]);
  assert.deepEqual(stats.sftp.closedHandles, ['00000080']);
  await transfer([{ profileId: 'alpha', path: server.path + '/' + name }], { profileId: null, path: local });
  assert.equal(await fs.readFile(path.join(local, name), 'utf8'), '你好');
  const upload = path.join(local, '上传-β.txt');
  await fs.writeFile(upload, 'hello');
  await transfer([{ profileId: null, path: upload }], server);
  assert.equal(await fs.readFile(path.join(home, path.basename(upload)), 'utf8'), 'hello');
  assert.ok(stats.sftp.reads.length && stats.sftp.writes.length);
  assert.equal(stats.sftp.closedHandles.length, stats.sftp.opens + 1);
});

test('257 small downloads cross the binary handle boundary with the default server', { timeout: 120000 }, async t => {
  const { home, local, transfer, stats } = await fixture(t);
  const names = Array.from({ length: 257 }, (_, index) => '小文件-' + index);
  await Promise.all(names.map(name => fs.writeFile(path.join(home, name), name)));
  await transfer(names.map(name => ({ profileId: 'alpha', path: server.path + '/' + name })),
    { profileId: null, path: local });
  assert.ok(stats.sftp.closedHandles.includes('00000080'));
  assert.equal(stats.sftp.closedHandles.length, stats.sftp.opens);
  for (const name of names) assert.equal(await fs.readFile(path.join(local, name), 'utf8'), name);
});
