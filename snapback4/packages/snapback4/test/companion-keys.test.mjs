import assert from 'node:assert/strict';
import { fork } from 'node:child_process';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { once } from 'node:events';
import test from 'node:test';
import { createLocalClient } from '../dist/local.js';
import { createClient } from '../dist/client.js';
import { memoryPersistence, webDevice } from '../dist/web.js';
import { AdmissionJournal } from '../dist/web-journal.js';
import { wasm, backend, snapshot } from './helpers/delivery-fixture.mjs';
import { fixture } from './delivery-fault-fixture.mjs';
import { hangBudget } from './helpers/wait.mjs';

const send = { kind: 'mutation', name: 'send' };
const args = { conversationId: 'c1', body: 'message' };
const url = 'http://companion.invalid';

test('local mutate writes companion keys and leaves them out of dispatch', { timeout: hangBudget(10) }, async t => {
  const opener = webDevice({ wasm, persist: memoryPersistence() });
  let core;
  const requests = [], admissions = [];
  const client = await createLocalClient({ url, persona: 'alice',
    device: { ...opener, async open(name) {
      core = await opener.open(name, backend);
      const initial = await core.call({ ...snapshot, page: { ...snapshot.page, store_id: 'companion-store' } });
      assert.equal(initial.denied, undefined, JSON.stringify(initial));
      await core.call({ op: 'set_meta', key: 'draft', value: 'unsent' });
      return { ...core, call(request, committed) {
        if (request.op === 'admit') admissions.push(request);
        return core.call(request, committed);
      } };
    } },
    fetch: async (input, init) => {
      requests.push({ path: new URL(input).pathname, body: init?.body });
      throw new TypeError('offline fixture');
    },
  });
  t.after(() => client.close());
  const companionKeys = [['draft', null], ['selection', 'next']];
  const writing = client.mutate(send, args, { waitSeconds: 0, companionKeys });
  companionKeys[1][1] = 'caller changed its array';
  const write = await writing;
  assert.equal(write.state, 'pending', JSON.stringify(write));
  assert.deepEqual(admissions[0].companion_keys, [['draft', null], ['selection', 'next']]);
  assert.ok(!('companion_keys' in admissions[0].entry));
  assert.equal((await core.call({ op: 'meta', key: 'draft' })).ok, null);
  assert.equal((await core.call({ op: 'meta', key: 'selection' })).ok, 'next');
  assert.ok(requests.every(({ body }) => !String(body).includes('companion_keys')));
});

test('the online-only client refuses companion keys before dispatch', async t => {
  const requests = [];
  const client = createClient({ url, persona: 'alice', fetch: async input => {
    requests.push(new URL(input).pathname);
    throw new TypeError('offline fixture');
  } });
  t.after(() => client.close());
  const reply = await client.mutate(send, args, { waitSeconds: 0, companionKeys: [['draft', null]] });
  assert.equal(reply.why?.code, 'E_ADMISSION_KEYS', JSON.stringify(reply));
  assert.ok(!requests.includes('/m/send'));
  assert.deepEqual(await client.pendingWrites(), []);
});

test('an ephemeral mutation refuses companion keys without sending a signal', async t => {
  const signals = [];
  const client = createClient({ url, persona: 'alice', fetch: async input => {
    const path = new URL(input).pathname;
    if (path === '/m/typing') signals.push(path);
    return Response.json({ state: 'sent', result: null });
  } });
  t.after(() => client.close());
  const typing = { kind: 'mutation', name: 'typing', ephemeral: true, renewMs: 1000 };
  const reply = await client.mutate(typing, {}, { companionKeys: [['draft', null]] });
  assert.equal(reply.state, 'failed', JSON.stringify(reply));
  assert.equal(reply.why.code, 'E_ADMISSION_KEYS');
  assert.deepEqual(signals, []);
});

test('an empty companion list is absent for web upload admission', async t => {
  const uploadBackend = structuredClone(backend);
  uploadBackend.programs.find(program => program.name === 'send').args.photo = { Optional: { Image: { max: 100000 } } };
  const opener = webDevice({ wasm, persist: memoryPersistence() });
  const core = await opener.open('companion-upload', uploadBackend);
  t.after(() => core.close());
  const initial = await core.call({ ...snapshot, page: { ...snapshot.page, store_id: 'companion-store' } });
  assert.equal(initial.denied, undefined, JSON.stringify(initial));
  const entry = { id: 'upload', seq: 1, op: 'send', args, viewer: 'dev:alice', now: 1,
    upload: { bytes: 'ff', argument: 'photo', store_id: 'companion-store' } };
  const admitted = await core.call({ op: 'admit_upload', entry, companion_keys: [] });
  assert.equal(admitted.ok?.upload.state, 'queued', JSON.stringify(admitted));
  assert.deepEqual(await core.call({ op: 'admit_upload', entry }), admitted);
});

test('a dispatched mutation carries its original arguments without companion metadata', { timeout: hangBudget(10) }, async t => {
  const host = await fixture(t);
  const write = await host.client.mutate(send, args, { companionKeys: [['selection', 'device-only-value']] });
  assert.equal(write.state, 'sent', JSON.stringify(write));
  assert.equal(host.sends.length, 1);
  assert.deepEqual(host.sends[0].args, args);
  assert.ok(!JSON.stringify(host.sends[0]).includes('device-only-value'));
  assert.equal((await host.core.call({ op: 'meta', key: 'selection' })).ok, 'device-only-value');
});

test('client bookkeeping metadata is refused before any companion admission', { timeout: hangBudget(10) }, async t => {
  const host = await fixture(t);
  const keys = ['server-clock', 'delivery-active', 'syncedAt:wall:1', 'media:manifest', 'media:bytes:asset'];
  for (const key of keys) {
    const write = await host.client.mutate(send, args, { waitSeconds: 0, companionKeys: [['selection', 'next'], [key, null]] });
    assert.equal(write.why?.code, 'E_ADMISSION_KEYS', `${key}: ${JSON.stringify(write)}`);
    assert.ok(write.why.message.includes(key));
  }
  assert.equal((await host.core.call({ op: 'meta', key: 'selection' })).ok, null);
  assert.deepEqual((await host.core.call({ op: 'queued' })).ok, []);
  assert.deepEqual(host.sends, []);
});

test('an older native dispatcher cannot admit by ignoring the companion field', { timeout: hangBudget(10) }, async t => {
  const opener = webDevice({ wasm, persist: memoryPersistence() });
  let core;
  const client = await createLocalClient({ url, persona: 'alice', fetch: async () => { throw new TypeError('offline fixture'); },
    device: { async open(name) {
      core = await opener.open(name, backend);
      await core.call({ ...snapshot, page: { ...snapshot.page, store_id: 'companion-store' } });
      return { close: () => core.close(), call({ companion_keys, ...request }, committed) {
        if (request.op === 'admit' && !request.entry) return Promise.resolve({ denied: { code: 'E_INPUT' } });
        return core.call(request, committed);
      } };
    } },
  });
  t.after(() => client.close());
  const write = await client.mutate(send, args, { waitSeconds: 0, companionKeys: [['selection', 'next']] });
  assert.equal(write.why?.code, 'E_ADMISSION_KEYS', JSON.stringify(write));
  assert.deepEqual((await core.call({ op: 'queued' })).ok, []);
});

test('web live and recovered admissions require a dispatcher that recognizes the field', async () => {
  const journal = new AdmissionJournal('older-web', true);
  let admitted = 0;
  const call = async request => {
    if (request.op === 'sync_state') return { ok: { store_id: 'older-web' } };
    if (request.op === 'next_submission') return { ok: 1 };
    if (request.op === 'meta') return { ok: null };
    if (!request.entry) return { denied: { code: 'E_INPUT' } };
    admitted++;
    return { ok: request.entry };
  };
  for (const replay_candidate of [false, true]) {
    const result = await journal.admitWith(call, { id: 'older-write', now: 1, replay_candidate }, 'older-web', undefined, undefined, [['selection', 'next']]);
    assert.equal(result.denied?.code, 'E_ADMISSION_KEYS', JSON.stringify(result));
  }
  assert.equal(admitted, 0);
});

async function worker(directory, mode, kill = false) {
  const child = fork(new URL('./helpers/companion-crash-worker.mjs', import.meta.url), [directory, mode], { stdio: ['ignore', 'ignore', 'pipe', 'ipc'] });
  let stderr = '';
  const messages = [];
  child.stderr.on('data', data => { stderr += data; });
  child.on('message', message => messages.push(message));
  const closed = once(child, 'exit');
  try {
    await writeFile(join(directory, `${mode}.pid`), String(child.pid));
    if (kill) {
      await Promise.race([once(child, 'message'), closed.then(() => {})]);
      assert.deepEqual(messages, [{ cut: mode }], stderr);
      child.kill('SIGKILL');
      assert.deepEqual(await closed, [null, 'SIGKILL']);
    } else {
      assert.deepEqual(await closed, [0, null], stderr);
    }
    return messages[0];
  } finally {
    if (child.exitCode === null && child.signalCode === null) child.kill('SIGKILL');
    await closed;
  }
}

test('a killed web journal recovers the outbox and companion keys together', { timeout: hangBudget(30) }, async t => {
  async function scenario(mode, kill, check) {
    const dir = await mkdtemp(join(tmpdir(), 'sb4-companion-cut-'));
    try {
      await worker(dir, 'setup');
      const result = await worker(dir, mode, kill);
      const image = JSON.parse(await readFile(join(dir, 'crash.json'), 'utf8'));
      const admitted = image.some(c => c.s === 'o' && c.k === 'companion-write');
      assert.equal(image.find(c => c.s === 'm' && c.k === 'client:draft')?.v, admitted ? undefined : 'unsent', mode);
      assert.equal(image.find(c => c.s === 'm' && c.k === 'client:selection')?.v, admitted ? 'next' : undefined, mode);
      const outbox = await worker(dir, 'inspect');
      assert.deepEqual(outbox, mode === 'before-capture' ? { outbox: [], draft: 'unsent', selection: null }
        : { outbox: ['companion-write'], draft: null, selection: 'next' }, mode);
      check?.(result);
    } finally { await rm(dir, { recursive: true, force: true }); }
  }
  let boundaries;
  await scenario('after-capture', true);
  await scenario('count', false, result => { boundaries = result.boundaries; });
  assert.ok(boundaries >= 4);
  const cuts = ['before-capture', 'before-batch', ...Array.from({ length: boundaries }, (_, i) => `batch-${i + 1}`),
    'after-write', 'before-commit', 'after-commit', 'after-call'];
  for (const cut of cuts) await scenario(cut, true);
  t.diagnostic(`${cuts.length + 1} process kills, including every change in the durable batch`);
});

test('the web journal recovers the full UTF-8 value bound even for escaped text', { timeout: hangBudget(10) }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'sb4-companion-bound-'));
  try {
    await worker(dir, 'setup');
    await worker(dir, 'large-capture', true);
    const result = await worker(dir, 'inspect');
    assert.deepEqual(result, { outbox: ['companion-write'], draft: null, selection: '\0'.repeat(64 * 1024) });
  } finally { await rm(dir, { recursive: true, force: true }); }
});
