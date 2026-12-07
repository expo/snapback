// `snapback4 <verb> --hosted` against two stubs on 127.0.0.1: the Expo API (GraphQL) and the control plane.
// No binary, no network, and the token cache goes under a temporary HOME (the module writes ~/.expo/).
import test from "node:test";
import assert from "node:assert/strict";
import http from "node:http";
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const listen = handler => new Promise(resolve => { const s = http.createServer(handler); s.listen(0, "127.0.0.1", () => resolve(s)); });
const urlOf = s => `http://127.0.0.1:${s.address().port}`;
const json = (res, status, body) => { res.writeHead(status, { "content-type": "application/json" }); res.end(JSON.stringify(body)); };
const token = n => ({ appName: "acme-app", environment: "production", controlPlaneUrl: "", token: `token-${n}`, expiresAt: new Date(Date.now() + 3600_000).toISOString() });
const mod = () => import("../bin/hosted.js");
const noBinary = () => { throw new Error("no binary in this test"); };

// One stub Expo API (it mints tokens) and one stub control plane per test; the environment points the module at them.
async function stubs(t, controlPlane) {
  const calls = { mints: 0, requests: [] };
  const expo = await listen((req, res) => { calls.mints++; json(res, 200, { data: { snapbackDeployments: { createAccessToken: token(calls.mints) } } }); });
  const cp = await listen((req, res) => { calls.requests.push(`${req.method} ${req.url} ${req.headers.authorization}`); controlPlane(req, res, calls); });
  const home = mkdtempSync(join(tmpdir(), "sb4-hosted-home-"));
  const saved = { ...process.env };
  Object.assign(process.env, { HOME: home, SB_EXPO_API_URL: urlOf(expo), SB_CONTROL_PLANE_URL: urlOf(cp), EXPO_TOKEN: "stub-expo-token", SB_PROJECT_ID: "00000000-0000-4000-8000-000000000001" });
  delete process.env.EXPO_STAGING; delete process.env.EXPO_LOCAL;
  t.after(() => {
    expo.close(); cp.close();
    for (const k of Object.keys(process.env)) if (!(k in saved)) delete process.env[k];
    Object.assign(process.env, saved);
    rmSync(home, { recursive: true, force: true });
  });
  return calls;
}

test("a 401 from the control plane mints one fresh token, then stops with E_AUTH (LLP 3000.044 D7)", async t => {
  const calls = await stubs(t, (req, res) => json(res, 401, { error: "unauthorized" }));
  const { hostedClient } = await mod();
  const c = await hostedClient({ dir: process.cwd() });
  await assert.rejects(c.api("GET", "/x"), { message: /^E_AUTH: / });
  assert.equal(calls.mints, 2, "the first token, then exactly one fresh one");
  assert.equal(calls.requests.length, 2, "the request, then one retry with the fresh token");
  assert.match(calls.requests[1], /Bearer token-2$/);
});

test("a non-JSON answer keeps the HTTP status for the wrapper's code map", async t => {
  await stubs(t, (req, res) => { res.writeHead(502, { "content-type": "text/html" }); res.end("<html><body>Bad Gateway</body></html>"); });
  const { hostedClient } = await mod();
  const c = await hostedClient({ dir: process.cwd() });
  await assert.rejects(c.api("GET", "/x"), error => error.status === 502 && /^502 Bad Gateway: Bad Gateway$/.test(error.message));
});

test("a dropped connection stops a POST with E_NETWORK; a GET that answers is returned", async t => {
  await stubs(t, (req, res) => json(res, 200, { ok: true }));
  const { hostedClient } = await mod();
  const c = await hostedClient({ dir: process.cwd() });
  const closed = await listen(() => {}); const nobody = urlOf(closed); await new Promise(r => closed.close(r));   // a port nobody listens on
  const dead = await hostedClient({ dir: process.cwd(), controlPlaneUrl: nobody });
  await assert.rejects(dead.api("POST", "/x", "{}"), { message: /^E_NETWORK: cannot reach the control plane/ });
  assert.deepEqual(await c.api("GET", "/x"), { ok: true });
});

test("the token cache is keyed by the Expo credential: another login never reuses a token", async t => {
  const calls = await stubs(t, (req, res) => json(res, 200, { ok: true }));
  const { accessToken } = await mod();
  const a = await accessToken({ appId: process.env.SB_PROJECT_ID, environment: "production" });
  const again = await accessToken({ appId: process.env.SB_PROJECT_ID, environment: "production" });
  assert.equal(again.token, a.token); assert.equal(calls.mints, 1, "a cache hit");
  process.env.EXPO_TOKEN = "someone-else";
  const b = await accessToken({ appId: process.env.SB_PROJECT_ID, environment: "production" });
  assert.notEqual(b.token, a.token); assert.equal(calls.mints, 2, "a different credential mints its own token");
  const cache = readFileSync(join(process.env.HOME, ".expo/snapback-hosting-tokens.json"), "utf8");
  assert.doesNotMatch(cache, /stub-expo-token|someone-else/, "the credential itself is never written");
  delete process.env.EXPO_TOKEN;
  await assert.rejects(accessToken({ appId: process.env.SB_PROJECT_ID, environment: "production" }), { message: /^E_AUTH: not logged in/ }, "no session, no cache hit");
});

test("init --hosted refuses to relink a folder linked on another Expo API unless --force", async t => {
  await stubs(t, (req, res) => json(res, 200, {}));
  const { runHosted } = await mod();
  const dir = mkdtempSync(join(tmpdir(), "sb4-hosted-init-")); t.after(() => rmSync(dir, { recursive: true, force: true }));
  mkdirSync(join(dir, "snapback"));
  const before = JSON.stringify({ projectId: "11111111-1111-4111-8111-111111111111", fullName: "@acme/app", expoApi: "https://api.expo.dev" });
  writeFileSync(join(dir, "snapback/hosting.json"), before);
  delete process.env.SB_PROJECT_ID;   // the folder decides
  await assert.rejects(runHosted(["init", dir], noBinary), { message: /^E_INPUT: .*links this folder on https:\/\/api\.expo\.dev/ });
  assert.equal(readFileSync(join(dir, "snapback/hosting.json"), "utf8"), before, "hosting.json is untouched");
});

test("flags take a value: --since and --tail reach the query and never become the directory", async t => {
  const calls = await stubs(t, (req, res) => json(res, 200, { logs: "", hidden: 0 }));
  const { runHosted } = await mod();
  assert.equal(await runHosted(["logs", "--since", "10m", "--tail", "5"], noBinary), 0);
  assert.match(calls.requests.at(-1), /^GET \/v1\/apps\/acme-app\/envs\/production\/logs\?tail=5&since=10m /);
  await assert.rejects(runHosted(["logs", "--since"], noBinary), { message: /^E_INPUT: --since needs a value/ });
  await assert.rejects(runHosted(["deploy", "--timeout", "5m"], noBinary), { message: /^E_INPUT: --timeout needs a whole number of minutes/ });
  await assert.rejects(runHosted(["status", "--env", "--json"], noBinary), { message: /^E_INPUT: --env needs a value/ });
});

test("a redirect is refused: neither the session nor the token follows it to another origin", async t => {
  await stubs(t, (req, res) => { res.writeHead(302, { location: "http://127.0.0.1:9/x" }); res.end(); });
  const { hostedClient, clean } = await mod();
  const c = await hostedClient({ dir: process.cwd() });
  await assert.rejects(c.api("GET", "/x"), { message: /^E_NETWORK: the control plane .* redirect/ });
  process.env.SB_EXPO_API_URL = process.env.SB_CONTROL_PLANE_URL;   // the Expo API stub now redirects too
  await assert.rejects(hostedClient({ dir: process.cwd(), environment: "staging" }), { message: /^E_EXPO_API: cannot reach .*redirect/ });
  assert.equal(clean("ok\x1b]52;c;AAAA\x07\ttab\nline"), "ok]52;c;AAAA\ttab\nline", "control characters never reach the terminal");
});

test("releases marks each deletion above the earlier life; info survives a missing size", async () => {
  const { releaseRows, formatInfo, describeSize } = await mod();
  const rows = releaseRows([{ id: "b", created_at: "2026-12-02T00:00:00Z" }, { id: "a", created_at: "2026-11-01T00:00:00Z" }], ["2026-11-15T00:00:00Z"]);
  assert.equal(rows.length, 3); assert.equal(rows[0].id, "b"); assert.match(rows[1], /app deleted 2026-11-15 00:00:00Z/); assert.equal(rows[2].id, "a");
  assert.equal(describeSize({ name: "s", cpuMillis: 500, memoryBytes: 512 * 1024 ** 2, diskBytes: 1024 ** 3 }), "s: 0.5 vCPU, 512 MiB memory, 1 GiB disk");
  const text = formatInfo({ app: "acme-app", env: "production", phase: "Deleted", size: null,
    usage: { awakeSeconds: 600, sampleSeconds: 60, cpu: { min: 10, avg: 20, max: 30 }, memory: { min: 1, avg: 2, max: 3 }, disk: { min: 1, avg: 2, max: 3 } } });
  assert.match(text, /Size      -/); assert.match(text, /CPU\s+10m\s+20m\s+30m\s+-/);
});
