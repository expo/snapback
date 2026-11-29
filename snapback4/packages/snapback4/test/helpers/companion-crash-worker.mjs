// Use the production synchronous journal and wasm dispatcher. Host persistence
// models one atomic IndexedDB batch with a staged file and an atomic rename.
import { readFile, writeFile, rename, open } from 'node:fs/promises';
import { existsSync, readFileSync, renameSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { admitNow } from '../../dist/admission.js';
import { webDevice } from '../../dist/web.js';
import { wasm, backend, snapshot } from './delivery-fixture.mjs';

const [directory, mode] = process.argv.slice(2);
const journalFile = join(directory, 'localStorage.json');
const fileFor = name => join(directory, `${encodeURIComponent(name)}.json`);
const journal = new Map(existsSync(journalFile) ? JSON.parse(readFileSync(journalFile, 'utf8')) : []);
function writeJournal() {
  writeFileSync(journalFile + '.tmp', JSON.stringify([...journal]));
  renameSync(journalFile + '.tmp', journalFile);
}
globalThis.window = { location: new URL('https://companion.invalid') };
Object.defineProperty(globalThis, 'localStorage', { value: {
  get length() { return journal.size; },
  key(index) { return [...journal.keys()][index] ?? null; },
  getItem(key) { return journal.get(key) ?? null; },
  setItem(key, value) { journal.set(key, value); writeJournal(); },
  removeItem(key) { journal.delete(key); writeJournal(); },
} });

async function park(label) {
  process.send({ cut: label });
  await new Promise(() => {});
}
const load = async name => existsSync(fileFor(name)) ? JSON.parse(await readFile(fileFor(name), 'utf8')) : [];
const persist = {
  async claim(name) { return { name, async release() {} }; }, load,
  async save(name, changes) {
    const storeFile = fileFor(name);
    const admission = changes.some(c => c.s === 'o' && c.k === 'companion-write');
    const cut = async label => { if (admission && mode === label) await park(label); };
    await cut('before-batch');
    const staged = new Map((await load(name)).map(c => [JSON.stringify([c.s, c.k]), c]));
    let position = 0;
    for (const c of changes) {
      const key = JSON.stringify([c.s, c.k]);
      if (c.v === null) staged.delete(key); else staged.set(key, c);
      await cut(`batch-${++position}`);
    }
    if (admission && mode === 'count') process.send({ boundaries: position });
    await writeFile(storeFile + '.tmp', JSON.stringify([...staged.values()]));
    await cut('after-write');
    const file = await open(storeFile + '.tmp', 'r');
    try { await file.sync(); } finally { await file.close(); }
    await cut('before-commit');
    await rename(storeFile + '.tmp', storeFile);
    await cut('after-commit');
  },
};
const core = await webDevice({ wasm, persist }).open('crash', mode === 'setup' ? backend : null);
const call = async request => {
  const reply = await core.call(request);
  if (reply.denied) throw Error(JSON.stringify(reply.denied));
  return reply.ok;
};
if (mode === 'setup') {
  await call({ ...snapshot, page: { ...snapshot.page, store_id: 'companion-store' } });
  await call({ op: 'set_meta', key: 'draft', value: 'unsent' });
} else if (mode === 'inspect') {
  process.send({ outbox: (await call({ op: 'queued' })).map(entry => entry.id),
    draft: await call({ op: 'meta', key: 'draft' }), selection: await call({ op: 'meta', key: 'selection' }) });
} else {
  const request = { op: 'admit', entry: { id: 'companion-write', op: 'send', seq: 1,
    args: { conversationId: 'c1', body: 'sent' }, viewer: 'dev:alice', now: 100,
    predictable: false, new_ids: [], predicted: [] },
    companion_keys: [['draft', null], ['selection', mode === 'large-capture' ? '\0'.repeat(64 * 1024) : 'next']] };
  if (mode === 'before-capture') await park(mode);
  const denied = admitNow(core, request);
  if (denied) throw Error(JSON.stringify(denied));
  if (mode === 'after-capture' || mode === 'large-capture') await park(mode);
  await call(request);
  if (mode === 'after-call') await park(mode);
}
await core.close();
