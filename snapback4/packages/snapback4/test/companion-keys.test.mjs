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
import { wasm, backend, snapshot } from './helpers/delivery-fixture.mjs';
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
