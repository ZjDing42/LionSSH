'use strict';

// These tests drive the compiled Rust service and a simulated loopback SSH
// server. Node.js/ssh2 are development tools only and are never distributed.
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const path = require('node:path');
const { createPrivateKey } = require('node:crypto');
const { ServiceHarness } = require('./helpers/service-harness.cjs');
const { localSshServer, echoServer, freePort, roundTrip } = require('./helpers/local-ssh.cjs');
const { profile, tunnel, delay } = require('./helpers/fixtures.cjs');
const { mineQueue, allQueue, queueCommand, gpuQueueCommand, mineQueueCommand, runningJobName } = require('./helpers/slurm-output.cjs');
const { makeSummary, cards: summaryCards } = require('./helpers/nvidia-summary.cjs');
const commands = require('./fixtures/commands.json');
const packageInfo = require('../package.json');

const SCAN = 'LION_STORAGE_V1\t1000\nHOME\t4096\t3\t2\t0\nTMP\t8192\t4\t3\t0\n';
const PREVIEW = 'LION_TMP_PREVIEW_V1\t1000\nTMP\t8192\t4\t3\t0\n';
const CLEANUP = 'LION_TMP_CLEANUP_V1\t1000\nRESULT\t3\t0\n';
const jobRecord = (id, owner = 'tester', uid = 1000) => `JobId=${id} JobName=train\n   UserId=${owner}(${uid}) GroupId=research(1000)\n   Priority=12345 Nice=0 Account=research QOS=normal\n   JobState=RUNNING Reason=None\n`;
function storageResponse(command) {
  if (command === commands.storage.scan) return SCAN;
  if (command === commands.storage.preview) return PREVIEW;
  if (command === commands.storage.cleanup1000) return CLEANUP;
  throw new Error('Unexpected storage fixture command');
}
async function dataDirectory(t) {
  const output = path.resolve(__dirname, '../test-output');
  await fs.mkdir(output, { recursive: true });
  const dir = await fs.mkdtemp(path.join(output, 'native-backend-'));
  t.after(async () => {
    assert.equal(path.dirname(dir).toLowerCase(), output.toLowerCase());
    await fs.rm(dir, { recursive: true, force: true });
  });
  return dir;
}
async function fixture(t, options = {}, backendOptions = {}) {
  const dir = await dataDirectory(t);
  const ssh = await localSshServer({ squeueResponse: command => command === queueCommand ? allQueue : mineQueue, storageResponse, ...options });
  let backend;
  t.after(async () => { try { await backend?.stop(); } finally { await ssh.close(); } });
  backend = new ServiceHarness(dir, backendOptions);
  await backend.invoke('initial');
  return { dir, ssh, backend };
}
async function connect(backend, input, secrets = { password: 'test-password' }) {
  await backend.invoke('save-profile', input);
  const watermark = backend.messages.length;
  await backend.invoke('connect', input.id, secrets);
  const key = await backend.trust(input.id, true, watermark);
  const state = await backend.state(input.id, value => value.status === 'connected', 'authenticated SSH');
  assert.equal(key.fingerprint.startsWith('SHA256:'), true);
  return state;
}
async function monitors(backend, id, predicate = () => true) {
  return backend.state(id, state => state.slurm.status === 'ready' && state.storage.status === 'ready' && predicate(state), 'Slurm and storage monitoring');
}

// The primary queue is ready before its optional allocation query starts.
// Include that first query in command counts taken before a GPU-only action.
async function waitForInitialGres(backend, ssh) {
  const command = `${gpuQueueCommand} -u tester`;
  await backend.waitFor(() => ssh.stats.slurmCommands.includes(command), 'initial personal Slurm GRES query');
  assert.equal(ssh.stats.slurmCommands.filter(c => c === command).length, 1);
}

const integration = { timeout: 40_000 };

test('native service initializes the existing data format, handles errors, and preserves encrypted credentials across restarts', integration, async t => {
  const dir = await dataDirectory(t);
  let backend = new ServiceHarness(dir);
  const ssh = await localSshServer();
  t.after(async () => { await backend.stop(); await ssh.close(); });
  const initial = await backend.invoke('initial');
  assert.deepEqual(initial.profiles, []);
  assert.deepEqual(initial.states, []);
  assert.equal(initial.version, packageInfo.version);
  assert.equal(initial.theme.preference, 'system');
  for (const name of ['profiles.json', 'credentials.json', 'known-hosts.json', 'settings.json']) JSON.parse(await fs.readFile(path.join(dir, name), 'utf8'));
  await assert.rejects(backend.invoke('constructor'), /不支持/);
  await assert.rejects(backend.invoke('save-profile', { name: 'invalid' }), /认证方式/);
  await assert.rejects(backend.invoke('set-theme', 'pink'), /白天|夜晚|系统/);
  assert.deepEqual(await backend.invoke('set-theme', 'dark'), { preference: 'dark', resolved: 'dark' });
  const input = profile(ssh, { autoReconnect: false });
  const saved = await backend.invoke('save-profile', input, { password: 'test-password', remember: true });
  assert.equal(saved.hasSavedSecret, true);
  const onDisk = JSON.parse(await fs.readFile(path.join(dir, 'profiles.json'), 'utf8'));
  assert.equal(onDisk[0].id, input.id);
  assert.equal(onDisk[0].hasSavedSecret, undefined);
  assert.deepEqual(onDisk[0].gpu, input.gpu);
  const ciphertext = await fs.readFile(path.join(dir, 'credentials.json'), 'utf8');
  assert.match(JSON.parse(ciphertext)[input.id], /^native:v1:/);
  assert.equal(ciphertext.includes('test-password'), false);
  await backend.stop();
  backend = new ServiceHarness(dir);
  const restored = await backend.invoke('initial');
  assert.equal(restored.profiles[0].hasSavedSecret, true);
  assert.deepEqual(restored.theme, { preference: 'dark', resolved: 'dark' });
  await backend.invoke('connect', input.id);
  const request = await backend.waitFor(messages => messages.find(message => message.event === 'lion:host-key')?.payload, 'host trust request');
  assert.equal(request.changed, false);
  assert.equal(request.host, input.host);
  assert.equal(request.port, input.port);
  assert.deepEqual((await backend.invoke('initial')).pendingHostKeys, [request]);
  await assert.rejects(backend.invoke('trust-host', input.id, true, 'wrong-fingerprint'), /已过期/);
  await backend.invoke('trust-host', input.id, true, request.fingerprint);
  await backend.state(input.id, state => state.status === 'connected', 'saved DPAPI secret authenticates');
  assert.deepEqual((await backend.invoke('initial')).pendingHostKeys, []);
  assert.deepEqual(JSON.parse(await fs.readFile(path.join(dir, 'known-hosts.json'), 'utf8'))[`127.0.0.1:${ssh.port}`], [ssh.fingerprint]);
  await backend.invoke('disconnect', input.id);
  await backend.invoke('delete-profile', input.id);
  assert.deepEqual((await backend.invoke('initial')).profiles, []);
  assert.deepEqual(JSON.parse(await fs.readFile(path.join(dir, 'credentials.json'), 'utf8')), {});
});

test('startup reports damaged data, recovers after repair, and never overwrites opaque legacy credentials', integration, async t => {
  const dir = await dataDirectory(t);
  await fs.writeFile(path.join(dir, 'profiles.json'), '{broken');
  const backend = new ServiceHarness(dir);
  t.after(() => backend.stop());
  await assert.rejects(backend.invoke('initial'), /无法读取配置 profiles.json/);
  assert.equal(await fs.readFile(path.join(dir, 'profiles.json'), 'utf8'), '{broken');
  const input = profile({ port: 2222 });
  const profileBytes = JSON.stringify([{ ...input, futureField: 'preserved' }]);
  await fs.writeFile(path.join(dir, 'profiles.json'), profileBytes);
  await fs.writeFile(path.join(dir, 'credentials.json'), JSON.stringify({ [input.id]: 'opaque-legacy-ciphertext' }));
  await fs.writeFile(path.join(dir, 'settings.json'), JSON.stringify({ theme: 'dark', futureField: 42 }));
  assert.equal((await backend.invoke('initial')).profiles[0].hasSavedSecret, true);
  assert.equal(await fs.readFile(path.join(dir, 'profiles.json'), 'utf8'), profileBytes);
  await assert.rejects(backend.invoke('connect', input.id), /重新输入密码或密钥口令/);
  await backend.invoke('set-theme', 'light');
  assert.equal(JSON.parse(await fs.readFile(path.join(dir, 'profiles.json'), 'utf8'))[0].futureField, 'preserved');
  assert.equal(JSON.parse(await fs.readFile(path.join(dir, 'settings.json'), 'utf8')).futureField, 42);
  assert.equal(JSON.parse(await fs.readFile(path.join(dir, 'credentials.json'), 'utf8'))[input.id], 'opaque-legacy-ciphertext');
});

test('forward and reverse tunnels carry actual bytes, verify route health, update live, and close on stdin EOF', integration, async t => {
  const { backend, ssh } = await fixture(t);
  const echo = await echoServer(); t.after(() => echo.close());
  const localPort = await freePort(); const remotePort = await freePort();
  const input = profile(ssh, { autoReconnect: false, tunnels: [tunnel('forward', localPort, echo.port), tunnel('reverse', remotePort, echo.port, 'remote')] });
  await connect(backend, input);
  const state = await backend.state(input.id, value => value.tunnels.length === 2 && value.tunnels.every(tunnel => tunnel.status === 'running' && tunnel.healthVerified), 'verified bidirectional tunnels');
  assert.ok(state.tunnels.every(tunnel => ['tcp-ok', 'probe-restricted'].includes(tunnel.healthStatus)));
  assert.equal(await roundTrip(localPort, 'Rust-forward-中文'), 'Rust-forward-中文');
  assert.equal(await roundTrip(remotePort, 'Rust-reverse-中文'), 'Rust-reverse-中文');
  await backend.invoke('set-tunnel', input.id, 'forward', false);
  await backend.state(input.id, value => value.tunnels.find(tunnel => tunnel.id === 'forward')?.status === 'stopped', 'disabled forward tunnel');
  await assert.rejects(roundTrip(localPort, 'disabled', 1000));
  assert.equal(await roundTrip(remotePort, 'reverse-still-live'), 'reverse-still-live');
  await backend.invoke('set-tunnel', input.id, 'forward', true);
  await backend.state(input.id, value => value.tunnels.find(tunnel => tunnel.id === 'forward')?.status === 'running', 'enabled forward tunnel');
  await backend.invoke('restart-tunnel', input.id, 'reverse');
  await backend.state(input.id, value => value.tunnels.find(tunnel => tunnel.id === 'reverse')?.status === 'running', 'restarted reverse tunnel');
  assert.equal(await roundTrip(remotePort, 'restarted'), 'restarted');
  backend.child.stdin.end();
  assert.equal(await backend.closed, 0);
  await assert.rejects(roundTrip(localPort, 'after-eof', 1000));
  await assert.rejects(roundTrip(remotePort, 'after-eof', 1000));
  assert.deepEqual(ssh.stats.rejectedCommands, []);
});

test('public-key authentication and pinned trust reconnect without another trust prompt', integration, async t => {
  const { backend, ssh } = await fixture(t);
  const input = profile(ssh, { authType: 'key', keyPath: ssh.keyPath, autoReconnect: false });
  await connect(backend, input, {});
  assert.ok(ssh.stats.authenticationMethods.includes('publickey'));
  await backend.invoke('disconnect', input.id);
  const watermark = backend.messages.length;
  await backend.invoke('connect', input.id);
  await backend.state(input.id, state => state.status === 'connected', 'reconnect using pinned public key');
  assert.equal(backend.messages.slice(watermark).some(message => message.event === 'lion:host-key'), false);
  assert.ok(ssh.stats.authenticated >= 2);
});

test('encrypted private keys accept saved passphrases after a native backend restart', integration, async t => {
  const dir = await dataDirectory(t);
  const ssh = await localSshServer();
  let backend = new ServiceHarness(dir);
  t.after(async () => { await backend.stop(); await ssh.close(); });
  const passphrase = 'fixture-key-passphrase-秘密';
  const keyPath = path.join(dir, 'fixture-encrypted-private-key.pem');
  const key = createPrivateKey(await fs.readFile(ssh.keyPath));
  await fs.writeFile(keyPath, key.export({ type: 'pkcs8', format: 'pem', cipher: 'aes-256-cbc', passphrase }));
  const input = profile(ssh, { authType: 'key', keyPath, autoReconnect: false });
  await backend.invoke('save-profile', input, { passphrase, remember: true });
  const credentials = await fs.readFile(path.join(dir, 'credentials.json'), 'utf8');
  assert.equal(credentials.includes(passphrase), false);
  assert.match(JSON.parse(credentials)[input.id], /^native:v1:/);
  await backend.stop();
  backend = new ServiceHarness(dir);
  await backend.invoke('connect', input.id);
  await backend.trust(input.id);
  await backend.state(input.id, state => state.status === 'connected', 'saved encrypted-key passphrase authenticates');
  assert.ok(ssh.stats.authenticationMethods.includes('publickey'));
});

test('host-key rejection and changed pinned fingerprints require a fresh confirmation', integration, async t => {
  const { backend, ssh, dir } = await fixture(t);
  const input = profile(ssh, { autoReconnect: false });
  await backend.invoke('save-profile', input);
  await backend.invoke('connect', input.id, { password: 'test-password' });
  const request = await backend.trust(input.id, false);
  await backend.state(input.id, state => state.status === 'error', 'rejected host key');
  assert.equal(ssh.stats.authenticated, 0);
  await assert.rejects(backend.invoke('trust-host', input.id, true, request.fingerprint), /已过期/);
  await backend.stop();
  await fs.writeFile(path.join(dir, 'known-hosts.json'), JSON.stringify({ [`127.0.0.1:${ssh.port}`]: ['SHA256:changed-old-key'] }));
  const changed = new ServiceHarness(dir); t.after(() => changed.stop());
  await changed.invoke('connect', input.id, { password: 'test-password' });
  const warning = await changed.trust(input.id, false);
  assert.equal(warning.changed, true);
  await changed.state(input.id, state => state.status === 'error', 'changed host key rejected');
  assert.equal(ssh.stats.authenticated, 0);
});

test('wrong passwords fail while another device can still connect and transport reconnect restores rules', integration, async t => {
  const { backend, ssh } = await fixture(t);
  const echo = await echoServer(); t.after(() => echo.close());
  const bindPort = await freePort();
  const wrong = profile(ssh, { id: 'wrong-password', autoReconnect: false });
  await backend.invoke('save-profile', wrong);
  await backend.invoke('connect', wrong.id, { password: 'wrong-password' });
  await backend.trust(wrong.id);
  await backend.state(wrong.id, value => value.status === 'error', 'authentication failure');
  const input = profile(ssh, { tunnels: [tunnel('reconnect-forward', bindPort, echo.port)] });
  // The endpoint is already pinned from the first explicit confirmation.
  await backend.invoke('save-profile', input);
  await backend.invoke('connect', input.id, { password: 'test-password' });
  await backend.state(input.id, value => value.status === 'connected' && value.tunnels[0]?.status === 'running', 'healthy independent device');
  assert.equal(await roundTrip(bindPort, 'before-drop'), 'before-drop');
  const authenticated = ssh.stats.authenticated;
  ssh.disconnectClients();
  await backend.state(input.id, value => value.status === 'reconnecting', 'transport reconnect starts');
  await backend.state(input.id, value => value.status === 'connected' && value.tunnels[0]?.status === 'running' && ssh.stats.authenticated > authenticated, 'transport reconnect restores tunnel', 20_000);
  assert.equal(await roundTrip(bindPort, 'after-reconnect'), 'after-reconnect');
  await backend.invoke('disconnect', input.id);
  await assert.rejects(roundTrip(bindPort, 'after-disconnect', 1000));
});

test('GPU CSV monitoring confirms idle cards, falls back to summary, and keeps distinct capability states', integration, async t => {
  // Structured metrics and the full process table describe the same GPUs.
  const summary = makeSummary({
    cards: [19, 8192].map((memoryUsedMiB, index) => ({ index, name: 'NVIDIA Test Card', memoryUsedMiB, memoryTotalMiB: 24576, utilization: 0 })),
    processes: [
      { index: 0, pid: 1000, type: 'G', name: '/usr/lib/xorg/Xorg', memory: 4 },
      { index: 1, pid: 4242, type: 'C', name: 'training', memory: 8192 },
    ],
  });
  const { backend, ssh } = await fixture(t, {
    squeueResponse: { stderr: 'squeue: command not found\n', exitCode: 127 },
    response: command => command === 'nvidia-smi' ? summary : undefined,
    summaryOutput: makeSummary({ cards: summaryCards.map((card, index) => {
      if (index === 0) return { ...card, name: 'NVIDIA RTX PRO 5000 Blac...', busId: '00000000:AB:00.0' };
      if (index === 1) return { ...card, name: 'NVIDIA RTX PRO 6000 Blac...', busId: '00000001:9A:00.0' };
      if (index === 2) return { ...card, name: 'NVIDIA RTX PRO 4000 Blac...', busId: '00000000:AC:00.0' };
      return card;
    }) }),
    gpuModels: '0001:9a:00.0\tNVIDIA RTX PRO 6000 Blackwell\n0000:ab:00.0\tNVIDIA RTX PRO 5000 Blackwell\n',
    gpuProcessResponse: command => {
      const pids = /ps -p ([0-9,]+) -o pid=,uid=,user:128=,etimes=/.exec(command)?.[1];
      assert.ok(pids, 'process lookup uses only numeric PID arguments');
      return `LION_GPU_PROCESSES_V1\t1000\n${pids.split(',').map(pid => `PROCESS\t${pid}\t1000\ttester\t60\t777\n`).join('')}END\n`;
    },
  });
  const gpu = { scope: 'all', enabled: true, intervalSec: 2, idleUtil: 5, idleMemoryMiB: 512, stableSamples: 2 };
  const input = profile(ssh, { autoReconnect: false, gpu });
  await connect(backend, input);
  const state = await backend.state(input.id, value => value.gpu.status === 'ready' && value.gpu.idleCount === 1, 'initial stable idle GPU samples');
  assert.equal(state.gpu.queryMode, 'csv'); assert.equal(state.gpu.total, 2);
  assert.equal(state.gpu.cards.find(card => card.uuid === 'GPU-busy').idle, false);
  assert.equal(state.gpu.processError, null);
  assert.deepEqual(state.gpu.cards.find(card => card.uuid === 'GPU-idle').processes, [], 'Xorg does not appear as a GPU user');
  const process = state.gpu.cards.find(card => card.uuid === 'GPU-busy').processes[0];
  assert.equal(process.pid, 4242); assert.equal(process.username, 'tester');
  assert.equal(process.elapsedSeconds, 60); assert.equal(process.canStop, true);
  ssh.setNvidiaResponse(command => command === 'nvidia-smi' ? undefined : { stderr: 'Structured query restricted by allocation\n', exitCode: 1 });
  await backend.invoke('refresh-gpu', input.id);
  const fallback = await backend.state(input.id, value => value.gpu.status === 'ready' && value.gpu.queryMode === 'summary', 'summary fallback');
  assert.equal(fallback.gpu.total, 8);
  assert.deepEqual(fallback.gpu.cards.slice(0, 3).map(card => card.name), [
    'NVIDIA RTX PRO 5000 Blackwell', 'NVIDIA RTX PRO 6000 Blackwell', 'NVIDIA RTX PRO 4000 Blac...',
  ]);
  await backend.invoke('refresh-gpu', input.id);
  assert.equal(ssh.stats.commands.filter(command => command.startsWith('for file in /proc/driver/nvidia/')).length, 1);
  ssh.setNvidiaResponse({ stderr: 'Insufficient Permissions\n', exitCode: 4 });
  await backend.invoke('refresh-gpu', input.id);
  const denied = await backend.state(input.id, value => value.gpu.status === 'error', 'temporary GPU permission failure');
  assert.equal(denied.gpu.availability, 'available');
  assert.equal(denied.gpu.total, 8, 'a temporary permission error must preserve previous valid card data');
  for (const [availability, response] of [
    ['absent', { stdout: 'No devices were found\n', exitCode: 6 }],
    ['unavailable', { stderr: '/bin/sh: 1: nvidia-smi: not found\n', exitCode: 127 }],
  ]) {
    ssh.setNvidiaResponse(response);
    await backend.invoke('refresh-gpu', input.id);
    const unavailable = await backend.state(input.id, value => value.gpu.availability === availability, `GPU ${availability}`);
    assert.equal(unavailable.status, 'connected');
    assert.equal(unavailable.gpu.total, 0); assert.deepEqual(unavailable.gpu.cards, []);
    assert.ok(unavailable.gpu.availabilityReason);
    assert.ok(unavailable.gpu.nextPollAt - unavailable.gpu.availabilityCheckedAt >= 59_000);
  }
  await backend.invoke('update-gpu', input.id, { ...gpu, enabled: false });
  const count = ssh.stats.commands.length; await delay(350);
  assert.equal(ssh.stats.commands.length, count);
  assert.deepEqual(ssh.stats.rejectedCommands, []);
});

test('Slurm scopes, priority, owner rechecks, injected identifiers and one-use cancellation confirmations remain guarded', integration, async t => {
  let owner = 'tester'; let cancelled = false; let priority = 3427;
  const { backend, ssh } = await fixture(t, {
    squeueResponse: command => (command === queueCommand ? allQueue : mineQueue)
      .replace('3427|', `${priority}|`).replace(cancelled ? /^.*4201.*\n/m : /$^/, ''),
    squeueGpuResponse: JSON.stringify({ jobs: [
      { job_id: 4201, user_name: 'tester', gres_detail: ['gpu:a100:4(IDX:5,0,2-3),nic:1(IDX:7)', 'gpu:a100:1(IDX:2)'] },
      { job_id: 4202, user_name: 'tester', gres_detail: ['gpu:1(IDX:4)'] },
      { job_id: 4203, user_name: 'another', gres_detail: [] },
    ] }),
    jobResponse: command => {
      if (command === commands.jobs['4201'].info) return jobRecord('4201', owner);
      if (command === commands.jobs['4203'].info) return jobRecord('4203', 'another');
      if (command === commands.jobs['4201'].cancel) { cancelled = true; return ''; }
      return { stderr: 'Invalid job id specified\n', exitCode: 1 };
    },
  });
  const input = profile(ssh, { autoReconnect: false }); await connect(backend, input);
  const mine = await monitors(backend, input.id, value => value.slurm.jobs[0]?.gpuIndices);
  assert.ok(ssh.stats.slurmCommands.includes(mineQueueCommand));
  assert.ok(ssh.stats.slurmCommands.includes(`${gpuQueueCommand} -u tester`));
  assert.deepEqual(mine.slurm.jobs.map(job => job.priority), [3427, 0]);
  assert.deepEqual(mine.slurm.jobs.map(job => job.gpuIndices), [[0, 2, 3, 5], undefined]);
  assert.equal(mine.slurm.jobs[0].name, runningJobName);
  await backend.invoke('set-slurm-scope', input.id, 'all');
  const all = await backend.state(input.id, value => value.slurm.scope === 'all' && value.slurm.jobs.length === 3
    && value.slurm.jobs[0]?.gpuIndices, 'all Slurm jobs with GPU indices');
  assert.ok(ssh.stats.slurmCommands.includes(queueCommand));
  assert.deepEqual(all.slurm.jobs.map(job => job.priority), [3427, 0, 98765]);
  assert.deepEqual(all.slurm.jobs.map(job => job.gpuIndices), [[0, 2, 3, 5], undefined, undefined]);
  priority = 4381;
  await backend.state(input.id, value => value.slurm.jobs[0]?.priority === 4381, 'automatic Slurm priority refresh', 36_000);
  assert.deepEqual(ssh.stats.jobCommands, [], 'automatic priority refresh only uses the scheduled queue query');
  priority = 5000;
  await backend.invoke('refresh-slurm', input.id);
  await backend.state(input.id, value => value.slurm.jobs[0]?.priority === 5000, 'manual Slurm priority refresh');
  await assert.rejects(backend.invoke('prepare-job-cancel', input.id, '4203'), /自己的作业|所属用户/);
  await assert.rejects(backend.invoke('cancel-job', input.id, '4201', 'unconfirmed'), /确认已失效/);
  for (const id of ['4201; id', '4201\nwhoami', '$(id)', '-1']) await assert.rejects(backend.invoke('prepare-job-cancel', input.id, id), /作业 ID/);
  const previous = await backend.invoke('prepare-job-cancel', input.id, '4201');
  assert.equal(previous.owner, 'tester'); assert.ok(previous.expiresAt > Date.now());
  assert.equal(cancelled, false);
  owner = 'another';
  await assert.rejects(backend.invoke('cancel-job', input.id, '4201', previous.token), /自己的作业|所属用户/);
  assert.equal(cancelled, false);
  owner = 'tester';
  const preparation = await backend.invoke('prepare-job-cancel', input.id, '4201');
  const result = await backend.invoke('cancel-job', input.id, '4201', preparation.token);
  assert.deepEqual(result, { jobId: '4201', cancelled: true });
  await assert.rejects(backend.invoke('cancel-job', input.id, '4201', preparation.token), /确认已失效|最新作业列表/);
  assert.equal(ssh.stats.jobCommands.filter(command => command.startsWith('scancel ')).length, 1);
  assert.deepEqual(ssh.stats.rejectedCommands, []);
});

test('Slurm scope changes and refreshes close superseded GRES channels before the server replies', integration, async t => {
  const { backend, ssh } = await fixture(t, {
    squeueGpuResponse: { delayMs: 20_000, stdout: '{"jobs":[]}' },
  });
  const input = profile(ssh, { autoReconnect: false });
  await connect(backend, input);
  const saw = (type, command) => ssh.stats.lifecycle.some(event => event.type === type && event.command === command);
  const mine = `${gpuQueueCommand} -u tester`;
  await backend.waitFor(() => saw('slurm-query-start', mine), 'personal GRES started');
  assert.ok(!saw('slurm-query-close', mine));
  const change = backend.invoke('set-slurm-scope', input.id, 'all');
  await backend.waitFor(() => saw('slurm-query-close', mine), 'scope change closes personal GRES', 3000);
  await change;
  await backend.waitFor(() => saw('slurm-query-start', gpuQueueCommand), 'all-scope GRES started');
  assert.ok(!saw('slurm-query-close', gpuQueueCommand));
  // Empty primary response means there is no second all-scope GRES channel.
  ssh.setSqueueResponse(mineQueue.split('\n')[0] + '\n');
  const refresh = backend.invoke('refresh-slurm', input.id);
  await backend.waitFor(() => saw('slurm-query-close', gpuQueueCommand), 'refresh closes all-scope GRES', 3000);
  await refresh;
  await backend.state(input.id, s => s.status === 'connected' && s.slurm.scope === 'all'
    && s.slurm.status === 'ready' && s.slurm.jobs.length === 0, 'same connection after channel cancellation');
});

test('Slurm log reads recheck running state and ownership, preserve paths, and read only the selected stream', integration, async t => {
  let owner = 'tester';
  let state = 'RUNNING';
  const { backend, ssh } = await fixture(t, {
    squeueResponse: command => command === queueCommand ? `${mineQueue}20|4203|batch|another|R|2:03|1|cpu09|other\n` : mineQueue,
    jobResponse: command => {
      if (command === commands.jobs['4201'].info) {
        return `${jobRecord('4201', owner).replace('RUNNING', state)}   StdOut=/data/job's logs/job.out\n   StdErr=/data/job's logs/job.err\n`;
      }
      if (command === commands.jobs['4203'].info) return jobRecord('4203', 'another');
      throw new Error(`Unexpected job query ${command}`);
    },
    jobLogResponse: command => {
      if (command.endsWith(` -- '/data/job'"'"'s logs/job.out' 0 '' 1048576`)) return '5:11 0 1\nYWJj';
      if (command.endsWith(` -- '/data/job'"'"'s logs/job.out' 3 '5:11' 1048576`)) return '5:11 3 0\nZA==';
      if (command.endsWith(` -- '/data/job'"'"'s logs/job.err' 0 '' 1048576`)) return 'MISSING\n';
      return { stderr: 'Unexpected log arguments', exitCode: 1 };
    },
  });
  const input = profile(ssh, { autoReconnect: false });
  await connect(backend, input);
  await monitors(backend, input.id);
  const read = (id, kind = 'stdout', cursor) => backend.invoke('read-job-log', input.id, id, kind, cursor);
  assert.deepEqual(await read('4201'), { status: 'ready', data: 'YWJj', cursor: { fileId: '5:11', offset: 3 }, reset: true, truncated: false, shared: false });
  assert.deepEqual(await read('4201', 'stdout', { fileId: '5:11', offset: 3 }), { status: 'ready', data: 'ZA==', cursor: { fileId: '5:11', offset: 4 }, reset: false, truncated: false, shared: false });
  assert.deepEqual(await read('4201', 'stderr'), { status: 'missing', shared: false });
  await assert.rejects(read('4202'), /自己正在运行/);
  await assert.rejects(read('4201; id'), /作业 ID/);
  await assert.rejects(read('4201', 'stdout', { fileId: '$(id)', offset: 3 }), /日志位置/);
  await backend.invoke('set-slurm-scope', input.id, 'all');
  await monitors(backend, input.id, value => value.slurm.scope === 'all' && value.slurm.jobs.length === 3);
  await assert.rejects(read('4203'), /自己正在运行/);
  owner = 'another';
  await assert.rejects(read('4201'), /自己正在运行/);
  owner = 'tester';
  state = 'COMPLETED';
  await assert.rejects(read('4201'), /自己正在运行/);
  assert.equal(ssh.stats.jobCommands.filter(command => command.startsWith('bash -o pipefail')).length, 3);
  assert.deepEqual(ssh.stats.rejectedCommands, []);
});

test('storage scan, guarded cleanup preview, root UID rejection and one-use tokens preserve the fixed command contract', integration, async t => {
  let previewUid = 1000; let cleanupUid = 1000;
  const { backend, ssh } = await fixture(t, { storageResponse: command => {
    if (command === commands.storage.scan) return SCAN;
    if (command === commands.storage.preview) return PREVIEW.replace('1000', String(previewUid));
    if (command === commands.storage.cleanup1000) return CLEANUP.replace('1000', String(cleanupUid));
    throw new Error('Unexpected storage command');
  } });
  const input = profile(ssh, { autoReconnect: false }); await connect(backend, input);
  const state = await monitors(backend, input.id);
  assert.equal(state.storage.homePath, '/home/tester');
  assert.equal(state.storage.homeBytes, 4096); assert.equal(state.storage.tmpBytes, 8192); assert.equal(state.storage.totalBytes, 12288);
  await assert.rejects(backend.invoke('cleanup-tmp', input.id, 'unconfirmed'), /确认已失效/);
  const preview = await backend.invoke('prepare-tmp-cleanup', input.id);
  assert.equal(preview.root, '/tmp'); assert.equal(preview.username, 'tester'); assert.equal(preview.uid, 1000);
  assert.equal(preview.fileCount, 3); assert.equal(preview.bytes, 8192); assert.ok(preview.expiresAt > Date.now());
  assert.equal(ssh.stats.storageCommands.filter(command => command === commands.storage.cleanup1000).length, 0);
  const result = await backend.invoke('cleanup-tmp', input.id, preview.token);
  assert.equal(result.deletedCount, 3); assert.equal(result.cleanupStatus, 'complete');
  await assert.rejects(backend.invoke('cleanup-tmp', input.id, preview.token), /确认已失效/);
  previewUid = 0;
  await assert.rejects(backend.invoke('prepare-tmp-cleanup', input.id), /root|UID/);
  previewUid = 1000;
  const mismatch = await backend.invoke('prepare-tmp-cleanup', input.id);
  cleanupUid = 1001;
  await assert.rejects(backend.invoke('cleanup-tmp', input.id, mismatch.token), /UID 不一致/);
  await assert.rejects(backend.invoke('cleanup-tmp', input.id, mismatch.token), /确认已失效/);
  assert.deepEqual(ssh.stats.rejectedCommands, []);
});

test('skipped storage roots contribute zero; genuine scan errors retain warnings and refresh restores usage', integration, async t => {
  let scan = SCAN.replace('TMP\t8192\t4\t3\t0', 'TMP\t0\t0\t0\t256');
  const { backend, ssh } = await fixture(t, { storageResponse: command => command === commands.storage.scan ? scan : storageResponse(command) });
  const input = profile(ssh, { autoReconnect: false }); await connect(backend, input);
  const missing = (await monitors(backend, input.id)).storage;
  assert.equal(missing.tmpBytes, null);
  assert.equal(missing.totalBytes, missing.homeBytes);
  assert.equal(missing.partial, false);
  assert.deepEqual(missing.warnings, []);
  scan = SCAN.replace('HOME\t4096\t3\t2\t0', 'HOME\t0\t0\t0\t256');
  await backend.invoke('refresh-storage', input.id);
  const skippedHome = (await monitors(backend, input.id)).storage;
  assert.equal(skippedHome.homeBytes, null);
  assert.equal(skippedHome.totalBytes, 8192);
  assert.equal(skippedHome.partial, false);
  assert.deepEqual(skippedHome.warnings, []);
  scan = SCAN.replace('TMP\t8192\t4\t3\t0', 'TMP\t0\t0\t0\t1');
  await backend.invoke('refresh-storage', input.id);
  const unreadable = (await monitors(backend, input.id)).storage;
  assert.equal(unreadable.tmpBytes, null);
  assert.equal(unreadable.totalBytes, unreadable.homeBytes);
  assert.equal(unreadable.partial, false);
  assert.deepEqual(unreadable.warnings, []);
  scan = SCAN.replace('TMP\t8192\t4\t3\t0', 'TMP\t512\t1\t1\t1');
  await backend.invoke('refresh-storage', input.id);
  const partial = (await monitors(backend, input.id, s => s.storage.tmpBytes === 512)).storage;
  assert.equal(partial.partial, true);
  assert.equal(partial.warnings.length, 1);
  scan = SCAN;
  await backend.invoke('refresh-storage', input.id);
  const restored = (await monitors(backend, input.id, s => s.storage.tmpBytes === 8192)).storage;
  assert.equal(restored.partial, false);
  assert.deepEqual(restored.warnings, []);
  assert.equal(restored.totalBytes, 12288);
});

test('disconnect cancels a stalled remote query promptly and invalidates confirmations across reconnects', integration, async t => {
  let hang = false;
  const { backend, ssh } = await fixture(t, {
    jobResponse: () => hang ? { hang: true } : jobRecord('4201'),
  });
  const input = profile(ssh, { autoReconnect: false }); await connect(backend, input); await monitors(backend, input.id);
  const job = await backend.invoke('prepare-job-cancel', input.id, '4201');
  const cleanup = await backend.invoke('prepare-tmp-cleanup', input.id);
  hang = true;
  const seen = ssh.stats.jobCommands.length;
  const pending = backend.invoke('prepare-job-cancel', input.id, '4201').then(() => ({ ok: true }), error => ({ error }));
  await backend.waitFor(() => ssh.stats.jobCommands.length > seen, 'stalled query reached server');
  const start = Date.now(); await backend.invoke('disconnect', input.id);
  assert.ok(Date.now() - start < 5000);
  assert.ok((await pending).error);
  hang = false;
  await backend.invoke('connect', input.id);
  await backend.state(input.id, value => value.status === 'connected', 'reconnected SSH'); await monitors(backend, input.id);
  await assert.rejects(backend.invoke('cancel-job', input.id, '4201', job.token), /确认已失效/);
  await assert.rejects(backend.invoke('cleanup-tmp', input.id, cleanup.token), /确认已失效/);
  assert.equal(ssh.stats.jobCommands.some(command => command.startsWith('scancel ')), false);
  assert.equal(ssh.stats.storageCommands.some(command => command.startsWith('# Lion tmp cleanup')), false);
});

test('forwarding-only diagnostics disable all remote execution channels', integration, async t => {
  const { backend, ssh } = await fixture(t, {}, { env: { LION_SLURM_DISABLED: '1', LION_STORAGE_DISABLED: '1' } });
  const input = profile(ssh, { autoReconnect: false }); await connect(backend, input);
  await delay(350); assert.deepEqual(ssh.stats.allCommands, []);
});

for (const slurm of [false, true]) {
  test(`GPU scope reuses the node deadline and SSH sample (Slurm=${slurm})`, integration, async t => {
    const { backend, ssh } = await fixture(t, {
      squeueResponse: slurm ? mineQueue : { stderr: 'squeue: command not found\n', exitCode: 127 },
      gpuRows: '0, GPU-test, NVIDIA Test, 24576, 1024, 50\n',
      summaryOutput: makeSummary({
        cards: [{ index: 0, name: 'NVIDIA Test', memoryUsedMiB: 1024, memoryTotalMiB: 24576, utilization: 50 }],
        processes: [{ index: 0, pid: 4242, type: 'C', name: 'training', memory: 1024 }],
      }),
      gpuProcessResponse: () => 'LION_GPU_PROCESSES_V1\t1000\nPROCESS\t4242\t1000\ttester\t60\t777\nEND\n',
    });
    const input = profile(ssh, { gpu: { enabled: true, scope: 'mine', intervalSec: 10, stableSamples: 1 } });
    await connect(backend, input);
    const { gpu: before } = await backend.state(input.id, s => s.gpu.status === 'ready'
      && s.slurm.availability === (slurm ? 'available' : 'unavailable'));
    assert.equal(before.effectiveScope, 'all');
    assert.equal(before.total, 1);
    if (slurm) await waitForInitialGres(backend, ssh);
    const counts = () => [ssh.stats.commands.length, ssh.stats.slurmCommands.length];
    const initial = counts();
    await delay(400);
    await backend.invoke('set-gpu-scope', input.id, 'mine');
    const { gpu: mine } = await backend.state(input.id, s => s.gpu.effectiveScope === 'mine' && s.gpu.status === 'ready');
    assert.equal(mine.lastUpdated, before.lastUpdated);
    assert.equal(mine.nextPollAt, before.nextPollAt);
    assert.equal(mine.total, slurm ? 0 : 1);
    await delay(500);
    assert.deepEqual(counts(), initial, 'no new node or Slurm commands before the deadline');
    await backend.invoke('set-gpu-scope', input.id, 'all');
    const { gpu: all } = await backend.state(input.id, s => s.gpu.effectiveScope === 'all'
      && s.gpu.status === 'ready' && s.gpu.lastUpdated > before.lastUpdated);
    assert.ok(all.nextPollAt > before.nextPollAt);
    assert.ok(ssh.stats.commands.length > initial[0]);
  });
}

for (const empty of [true, false]) {
  test('Slurm automatically monitors personal GPUs with ' + (empty ? 'zero jobs' : 'a running job'), integration, async t => {
    const { backend, ssh } = await fixture(t, {
      response: { stdout: 'No devices were found\n', exitCode: 6 },
      squeueResponse: empty ? mineQueue.split('\n')[0] + '\n' : mineQueue,
      runningQueue: empty ? '' : require('./helpers/slurm-output.cjs').runningQueue
    });
    const input = profile(ssh, { gpu: { enabled: true, intervalSec: 5 } });
    await connect(backend, input);
    const {gpu} = await monitors(backend, input.id, s => s.gpu.jobGpuStatus === (empty ? 'no-running-jobs' : 'ready'));
    assert.equal(gpu.autoSwitchedToMine, true);
    assert.equal(gpu.effectiveScope, 'mine');
    assert.equal(gpu.probedJobCount, empty ? 0 : 1);
    const probes = ssh.stats.slurmCommands.filter(c => c.startsWith('srun '));
    assert.deepEqual(probes, []);
    if (empty) assert.deepEqual(ssh.stats.gpuStreams, []);
    else {
      assert.equal(gpu.cards.length, 16);
      assert.ok(gpu.cards.every(c => c.jobId === '4201' && c.source === 'slurm-job'));
      assert.deepEqual(new Set(gpu.cards.map(c => c.nodeName)), new Set(['gpu01', 'gpu02']));
      assert.equal(new Set(gpu.cards.map(c => c.uuid)).size, 16);
      await waitForInitialGres(backend, ssh);
      const commands = ssh.stats.allCommands.length;
      await backend.invoke('refresh-gpu', input.id);
      assert.deepEqual(ssh.stats.gpuStreams, [{job:'4201', samples:2, closed:false}]);
      assert.equal(ssh.stats.allCommands.length, commands);
      ssh.setSqueueResponse(mineQueue.replace('|R|', '|CG|'));
      await backend.invoke('refresh-slurm', input.id);
      await backend.state(input.id, s => s.gpu.jobGpuStatus === 'no-running-jobs');
      await backend.waitFor(() => ssh.stats.gpuStreams[0].closed, 'completing step closes stdin');
      assert.equal(ssh.stats.gpuStreams[0].samples, 2);
    }
    assert.deepEqual(ssh.stats.rejectedCommands, []);
  });
}

test('Slurm stream follows timer, pause, scope and disconnect without issuing cancellation commands', integration, async t => {
  const { backend, ssh } = await fixture(t, {response:{stderr:'nvidia-smi: command not found',exitCode:127}});
  const input = profile(ssh, {gpu:{enabled:true,intervalSec:2}});
  await connect(backend, input);
  const {gpu} = await monitors(backend, input.id, s => s.gpu.jobGpuStatus === 'ready');
  await backend.state(input.id, s => s.gpu.lastUpdated >= gpu.nextPollAt && s.gpu.status === 'ready');
  assert.deepEqual(ssh.stats.gpuStreams, [{job:'4201',samples:2,closed:false}]);
  await backend.invoke('update-gpu', input.id, {...input.gpu, enabled:false});
  await backend.waitFor(() => ssh.stats.gpuStreams[0].closed);
  await backend.invoke('update-gpu', input.id, input.gpu);
  await backend.waitFor(() => ssh.stats.gpuStreams[1]?.samples);
  await backend.invoke('set-gpu-scope', input.id, 'all');
  await backend.waitFor(() => ssh.stats.gpuStreams[1].closed);
  await backend.state(input.id, s => s.gpu.status === 'ready' && s.gpu.effectiveScope === 'all');
  await backend.invoke('set-gpu-scope', input.id, 'mine');
  await backend.waitFor(() => ssh.stats.gpuStreams[2]?.samples);
  await backend.invoke('disconnect', input.id);
  await backend.waitFor(() => ssh.stats.gpuStreams[2].closed);
  assert.ok(!ssh.stats.allCommands.some(c => c.includes('scancel')));
});

test('Slurm job disappearance interrupts an in-flight GPU step', integration, async t => {
  const { backend, ssh } = await fixture(t, {
    response:{stdout:'No devices were found',exitCode:6}, streamResponse: () => ({hang:true}),
  });
  const input = profile(ssh, {gpu:{enabled:true,intervalSec:30}});
  await connect(backend, input);
  await backend.waitFor(() => ssh.stats.gpuStreams[0]?.samples);
  ssh.setSqueueResponse(mineQueue.split('\n')[0] + '\n');
  await backend.invoke('refresh-slurm', input.id);
  await backend.waitFor(() => ssh.stats.gpuStreams[0].closed, 'cancel blocked sampler', 3000);
  const {gpu} = await backend.state(input.id, s => s.gpu.jobGpuStatus === 'no-running-jobs');
  assert.equal(gpu.total, 0);
  assert.ok(!gpu.error);
});

test('Slurm stream pauses on failed queue query and resumes only with a confirmed allocation', integration, async t => {
  const { backend, ssh } = await fixture(t, {response:{stdout:'No devices were found',exitCode:6}});
  const input = profile(ssh, {gpu:{enabled:true,intervalSec:30}});
  await connect(backend, input);
  const {gpu} = await monitors(backend, input.id, s => s.gpu.jobGpuStatus === 'ready');
  ssh.setSqueueResponse({stderr:'squeue: slurmctld unavailable',exitCode:1});
  await backend.invoke('refresh-slurm', input.id);
  await backend.waitFor(() => ssh.stats.gpuStreams[0].closed);
  const failed = await backend.state(input.id, s => s.gpu.status === 'error');
  assert.equal(failed.gpu.lastUpdated, gpu.lastUpdated);
  await backend.invoke('refresh-gpu', input.id);
  assert.equal(ssh.stats.gpuStreams.length, 1);
  ssh.setSqueueResponse(mineQueue);
  await backend.invoke('refresh-slurm', input.id);
  await backend.invoke('refresh-gpu', input.id);
  await backend.state(input.id, s => s.gpu.status === 'ready' && s.gpu.lastUpdated > gpu.lastUpdated);
  assert.equal(ssh.stats.gpuStreams.length, 2);
});

test('Slurm stream interruption retains good sample and falls back to finite probe', integration, async t => {
  const { backend, ssh } = await fixture(t, {
    response:{stdout:'No devices were found',exitCode:6}, streamResponse: r => r.samples > 1 ? {fail:true} : null,
  });
  const input = profile(ssh, {gpu:{enabled:true,intervalSec:30}});
  await connect(backend, input);
  const {gpu} = await monitors(backend, input.id, s => s.gpu.jobGpuStatus === 'ready');
  await backend.invoke('refresh-gpu', input.id);
  const failed = await backend.state(input.id, s => s.gpu.status === 'error');
  assert.equal(failed.gpu.lastUpdated, gpu.lastUpdated);
  assert.deepEqual(failed.gpu.cards, gpu.cards);
  await backend.invoke('refresh-gpu', input.id);
  await backend.state(input.id, s => s.gpu.status === 'ready' && s.gpu.lastUpdated > gpu.lastUpdated);
  assert.equal(ssh.stats.gpuStreams.length, 1);
  assert.ok(ssh.stats.slurmCommands.some(c => c.startsWith('srun --jobid=4201 ')));
});

test('Slurm stream ignores complete-looking output from a timed-out rank', integration, async t => {
  const { backend, ssh } = await fixture(t, {
    response:{stdout:'No devices were found',exitCode:6},
    streamResponse: r => ({codes:r.samples === 1 ? [0,124] : [124,124]}),
  });
  const input = profile(ssh, {gpu:{enabled:true,intervalSec:30}});
  await connect(backend, input);
  const {gpu} = await monitors(backend, input.id, s => s.gpu.partial && s.gpu.total === 8);
  assert.ok(gpu.cards.every(c => c.nodeName === 'gpu01'));
  await backend.invoke('refresh-gpu', input.id);
  const {gpu:failed} = await backend.state(input.id, s => s.gpu.status === 'error');
  assert.equal(failed.error, '远程指令执行超时');
  assert.equal(failed.lastUpdated, gpu.lastUpdated);
});

test('Slurm streams isolate failed steps and discard departed job cards before GRES metadata', integration, async t => {
  let slow = false;
  const { backend, ssh } = await fixture(t, {
    response:{stdout:'No devices were found',exitCode:6},
    squeueResponse:mineQueue + '3426|4209|gpu|tester|R|0:10:00|1|gpu03|train\n',
    squeueGpuResponse: () => ({stdout:'{"jobs":[]}',delayMs:slow ? 2000 : 0}),
    streamResponse: r => r.job === '4209' ? {fail:true} : null,
    jobGpuResponse: () => ({stderr:'step failed',exitCode:1}),
  });
  const input = profile(ssh, {gpu:{enabled:true,intervalSec:30}});
  await connect(backend, input);
  await monitors(backend, input.id, s => s.gpu.partial && s.gpu.total === 16);
  await backend.invoke('refresh-gpu', input.id);
  const healthy = ssh.stats.gpuStreams.find(c => c.job === '4201');
  assert.equal(healthy.samples, 2);
  assert.equal(healthy.closed, false);
  slow = true;
  ssh.setSqueueResponse(mineQueue.replace('|R|', '|CG|') + '3426|4209|gpu|tester|R|0:10:00|1|gpu03|train\n');
  const refresh = backend.invoke('refresh-slurm', input.id);
  await backend.waitFor(() => healthy.closed, 'close CG before slow metadata', 1500);
  await refresh;
  const {gpu} = await backend.state(input.id, s => s.gpu.status === 'error');
  assert.equal(gpu.total, 0);
  assert.equal(gpu.lastUpdated, null);
  assert.deepEqual(gpu.cards, []);
});

test('Slurm single-node and multi-node partial-rank GPU probes demultiplex --label cleanly', integration, async t => {
  const rank0Summary = makeSummary({
    cards: [{ index: 0, name: 'NVIDIA A100-SXM4-64GB', memoryUsedMiB: 1024, memoryTotalMiB: 65536, utilization: 80 }],
    processes: [{ index: 0, pid: 5001, type: 'C', name: 'python', memory: 1024 }],
  });
  const label = (rank, text) => text.trimEnd().split('\n').map(line => `${rank}: ${line}`).join('\n') + '\n';
  const { backend, ssh } = await fixture(t, {
    response: { stdout: 'No devices were found\n', exitCode: 6 },
    squeueResponse: 'PRIORITY|JOBID|PARTITION|USER|ST|TIME|NODES|NODELIST(REASON)|NAME\n3427|4201|gpu|tester|R|1:02:03|1|gpu05|train_single\n3426|4209|gpu|tester|R|0:10:00|2|gpu[10-11]|train_multi\n',
    runningQueue: '4201|train_single|1|gpu05\n4209|train_multi|2|gpu[10-11]\n',
    streamResponse: () => ({fail:true}),
    jobGpuResponse: command => {
      if (command.includes('--jobid=4201 ')) {
        return label(0, rank0Summary);
      }
      if (command.includes('--jobid=4209 ')) {
        return {
          stdout: label(0, rank0Summary),
          stderr: '1: Failed to initialize NVML\n',
          exitCode: 1,
        };
      }
      return { stderr: 'unexpected srun', exitCode: 1 };
    },
  });
  const input = profile(ssh, { gpu: { enabled: true, intervalSec: 5 } });
  await connect(backend, input);
  const failed = await monitors(backend, input.id, s => s.gpu.status === 'error' && s.gpu.totalJobCount === 2);
  assert.equal(failed.gpu.lastUpdated, null);
  await backend.invoke('refresh-gpu', input.id);
  const { gpu } = await monitors(backend, input.id, s => s.gpu.totalJobCount === 2 && s.gpu.cards.length === 2);
  assert.equal(gpu.partial, true);
  assert.equal(gpu.probedJobCount, 1);
  assert.equal(gpu.totalJobCount, 2);
  const single = gpu.cards.find(c => c.jobId === '4201');
  const partialMulti = gpu.cards.find(c => c.jobId === '4209');
  assert.ok(single && partialMulti);
  assert.equal(single.nodeName, 'gpu05');
  assert.equal(single.uuid, 'job-4201-gpu05-GPU-0');
  assert.equal(partialMulti.nodeName, 'gpu10');
  assert.equal(partialMulti.uuid, 'job-4209-r0-GPU-0');
  const batchProbes = ssh.stats.slurmCommands.filter(c => c.startsWith('# Lion job gpu batch v1\n'));
  const directProbes = ssh.stats.slurmCommands.filter(c => c.startsWith('srun '));
  assert.ok(batchProbes.length >= 1, 'multiple jobs must use single-channel batching');
  assert.deepEqual(directProbes, [], 'multiple jobs must not open per-job srun SSH channels');
  assert.ok(batchProbes[0].includes('run_job 4201 1'));
  assert.ok(batchProbes[0].includes('run_job 4209 2'));
  assert.deepEqual(ssh.stats.rejectedCommands, []);
});

test('Slurm multi-job GPU probing batches 8 running jobs into one SSH channel', integration, async t => {
  const jobIds = Array.from({ length: 8 }, (_, idx) => String(620001 + idx));
  const label = (rank, text) => text.trimEnd().split('\n').map(line => `${rank}: ${line}`).join('\n') + '\n';
  const squeueRows = jobIds
    .map((id, idx) => `${3000 + idx}|${id}|boost_usr_prod|tester|R|0:15:00|1|lrdn0${100 + idx}|train_${idx}`)
    .join('\n');
  const runningRows = jobIds
    .map((id, idx) => `${id}|train_${idx}|1|lrdn0${100 + idx}`)
    .join('\n') + '\n';
  const { backend, ssh } = await fixture(t, {
    response: { stderr: 'bash: nvidia-smi: command not found\n', exitCode: 127 },
    squeueResponse: `PRIORITY|JOBID|PARTITION|USER|ST|TIME|NODES|NODELIST(REASON)|NAME\n${squeueRows}\n`,
    runningQueue: runningRows,
    jobGpuResponse: command => {
      const match = /--jobid=(\d+)/.exec(command);
      const id = Number(match?.[1] || 0);
      const summary = makeSummary({
        cards: [{ index: 0, name: 'NVIDIA A100-SXM-64GB', memoryUsedMiB: (id % 100) * 100, memoryTotalMiB: 65536, utilization: id % 100 }],
        processes: [],
      });
      return label(0, summary);
    },
  });
  const input = profile(ssh, { gpu: { enabled: true, intervalSec: 60 } });
  await connect(backend, input);
  const { gpu } = await monitors(backend, input.id, s => s.gpu.jobGpuStatus === 'ready' && s.gpu.cards.length === 8);
  assert.equal(gpu.autoSwitchedToMine, true);
  assert.equal(gpu.effectiveScope, 'mine');
  assert.equal(gpu.partial, false);
  assert.equal(gpu.probedJobCount, 8);
  assert.equal(gpu.totalJobCount, 8);
  assert.deepEqual(gpu.cards.map(c => c.jobId), jobIds);
  const batchProbes = ssh.stats.slurmCommands.filter(c => c.startsWith('# Lion job gpu batch v1\n'));
  const directProbes = ssh.stats.slurmCommands.filter(c => c.startsWith('srun '));
  assert.equal(batchProbes.length, 1, 'all 8 jobs must be probed in exactly one SSH exec channel');
  assert.deepEqual(directProbes, []);
  assert.deepEqual(ssh.stats.rejectedCommands, []);
});

test('sync retires active transport and NUL leaves host pins untouched', integration, async t => {
  const { dir, backend, ssh } = await fixture(t);
  const config = path.join(dir, 'fixture-config');
  const known = path.join(dir, 'known-hosts.json');
  const before = await fs.stat(known);
  const contents = await fs.readFile(known);
  const include = path.join(dir, 'fixture-targets');
  await fs.writeFile(config, 'Include fixture-targets\n');
  const writeHost = async host => {
    await fs.writeFile(include, ['Host fixture', 'HostName ' + host, 'Port ' + ssh.port,
      'User tester', 'IdentityAgent none', 'IdentityFile none', 'IdentitiesOnly yes',
      'StrictHostKeyChecking accept-new', 'UserKnownHostsFile NUL'].join('\n'));
  };
  await writeHost('127.0.0.1');
  await backend.invoke('set-ssh-config-path', config);
  const hosts = await backend.invoke('list-ssh-config-hosts');
  const { draft } = hosts.find(h => h.alias === 'fixture');
  await backend.invoke('save-profile', draft);
  await backend.invoke('connect', draft.id, {password:'test-password'});
  await backend.state(draft.id, s => s.status === 'connected', 'auto password');
  await writeHost('localhost');
  const preview = await backend.invoke('preview-ssh-config-path', config);
  assert.deepEqual(preview.devices, [draft.name]);
  await writeHost('different-target.invalid');
  await assert.rejects(backend.invoke('set-ssh-config-path', config, preview.token), /重新应用/);
  const unchanged = await backend.invoke('initial');
  assert.equal(unchanged.profiles[0].host, '127.0.0.1');
  assert.equal(unchanged.states.find(s => s.profileId === draft.id).status, 'connected');
  await writeHost('localhost');
  await backend.invoke('set-ssh-config-path', config, preview.token);
  await backend.state(draft.id, s => s.status === 'disconnected', 'retired old endpoint');
  assert.equal((await backend.invoke('initial')).profiles[0].host, 'localhost');
  assert.equal((await fs.stat(known)).mtimeMs, before.mtimeMs);
  assert.deepEqual(await fs.readFile(known), contents);
});
