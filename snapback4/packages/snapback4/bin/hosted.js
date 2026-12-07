// `snapback4 <verb> --hosted`: the verbs of a backend hosted by Expo (EAS Hosting for backends).
//   init --hosted [dir] [--account NAME] [--name SLUG] [--yes]   link the folder to an Expo project: snapback/hosting.json
//   deploy --hosted [dir] [--env production]     check locally, upload snapback/ + package.json, follow the steps
//   releases --hosted [--env production]         the history of the environment
//   rollback --hosted --to N [--env production]  back to a release
//   status | activity | logs | envs --hosted     the environment, its events, the server log, the environments
//   delete --hosted                              the whole app (every environment)
//   whoami --hosted                              the Expo project, the environment, the control plane
//   info --hosted                                region, size, state, CPU/memory/disk min/avg/max over the last 24 h
// Identity: the Expo login, read the way eas-cli and @expo/cli read it (a documented contract, not a
// dependency): EXPO_TOKEN first (CI, robots), then the session of `eas login` / `npx expo login` in
// ~/.expo/state.json (`~/.expo-staging` with EXPO_STAGING, `~/.expo-local` with EXPO_LOCAL). With it, the Expo API
// issues an access token scoped to one project (the Expo project of snapback/hosting.json, written by `init --hosted`;
// or expo.extra.eas.projectId of app.json when the project also has an Expo app) and one environment
// (GraphQL snapbackDeployments.createAccessToken); the control plane builds and runs the release and never
// sees the Expo session. This CLI talks to nothing else, and never runs eas-cli: a backend alone has no
// Expo app configuration, so the link is made here (user decision 2026-11-14, LLP 3000.044 D13).
// @ref LLP 3000.044#1 — one CLI, the Expo login: the session is read here, never implemented.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { basename, join, relative, resolve } from "node:path";
import { createInterface } from "node:readline";

export const expoHome = () => join(homedir(), process.env.EXPO_STAGING ? ".expo-staging" : process.env.EXPO_LOCAL ? ".expo-local" : ".expo");
export const stateJsonPath = () => join(expoHome(), "state.json");
export const expoApiUrl = () => process.env.SB_EXPO_API_URL ?? (process.env.EXPO_STAGING ? "https://staging-api.expo.dev" : process.env.EXPO_LOCAL ? "http://127.0.0.1:3000" : "https://api.expo.dev");

// The headers eas-cli sends: `authorization: Bearer` for an access token, `expo-session` for a session.
export function sessionHeaders() {
  if (process.env.EXPO_TOKEN) return { authorization: `Bearer ${process.env.EXPO_TOKEN}` };
  try {
    const secret = JSON.parse(readFileSync(stateJsonPath(), "utf8"))?.auth?.sessionSecret;
    if (secret) return { "expo-session": secret };
  } catch (error) { if (error.code !== "ENOENT") throw error; }
  throw new Error(`E_AUTH: not logged in to Expo\n  rewrite: run "eas login" or "npx expo login" (or set EXPO_TOKEN); looked in ${stateJsonPath()}`);
}

// The Expo project of the folder: snapback/hosting.json (written by `init --hosted`), else `extra.eas.projectId`
// of app.json (written by `eas init` when the project also has an Expo app), so both tools share one id.
export const hostingPath = dir => join(dir, "snapback", "hosting.json");
const readJson = file => (existsSync(file) ? JSON.parse(readFileSync(file, "utf8")) : null);
export function projectId(dir, explicit) {
  if (explicit) return explicit;
  if (process.env.SB_PROJECT_ID) return process.env.SB_PROJECT_ID;
  const hosting = readJson(hostingPath(dir)), norm = u => String(u ?? "").replace(/\/+$/, "");
  // A folder linked on one Expo API (local, staging, production) and used against another would mint tokens for a project id that API does not know.
  if (hosting?.projectId && hosting.expoApi && norm(hosting.expoApi) !== norm(expoApiUrl())) throw Object.assign(new Error(`E_INPUT: ${relative(dir, hostingPath(dir))} links this folder on ${hosting.expoApi}, this session talks to ${expoApiUrl()}\n  rewrite: use the same EXPO_LOCAL / EXPO_STAGING as when you linked it, or relink with "snapback4 init --hosted --force"`), { linkedElsewhere: true });
  const linked = hosting?.projectId ?? readJson(join(dir, "app.json"))?.expo?.extra?.eas?.projectId;
  if (linked) return linked;
  throw new Error(`E_INPUT: ${dir} is not linked to an Expo app\n  rewrite: run "snapback4 init --hosted" (it writes ${relative(dir, hostingPath(dir))}), or pass --app-id <uuid>`);
}

// @ref LLP 3000.044#3 — the link is made by `init --hosted`, not by `eas init`; a cross-API relink needs --force.
// `init --hosted`: link the folder to an Expo project (the account and the project name of a dashboard
// project), as `eas init` does for an Expo app, without eas-cli: the account from the session, the slug
// from package.json (or --name), the app found or created by `@account/slug`, the id in snapback/hosting.json.
// A package.json is written when there is none: deploy ships it and the build reads it.
const slugify = s => s.toLowerCase().replace(/^@[^/]+\//, "").replace(/[^a-z0-9-]+/g, "-").replace(/^-+|-+$/g, "").slice(0, 40);
async function ask(question) {
  if (!process.stdin.isTTY) return null;
  const rl = createInterface({ input: process.stdin, output: process.stdout });
  try { return (await new Promise(r => rl.question(question, r))).trim() || null; } finally { rl.close(); }
}
async function init(dir, { account: accountFlag, name: nameFlag, yes, force }) {
  const hosting = hostingPath(dir);
  let linked = null;
  try { linked = projectId(dir); } catch (error) { if (error.linkedElsewhere && !force) throw error; /* else not linked: the normal case */ }
  if (linked && !force) { console.log(`already linked: Expo project ${linked} (${existsSync(hosting) ? relative(dir, hosting) : "app.json"}); --force relinks`); return 0; }
  const me = (await graphql(`{ meUserActor { username accounts { id name } } }`)).meUserActor;
  if (!me) throw new Error("E_AUTH: the Expo session is not valid\n  rewrite: run \"eas login\" again");
  const names = me.accounts.map(a => a.name);
  const accountName = accountFlag ?? (names.length === 1 ? names[0] : await ask(`Which account should own this project? [${names.join(", ")}] `));
  const account = me.accounts.find(a => a.name === accountName);
  if (!account) throw new Error(`E_INPUT: no account "${accountName ?? ""}" for ${me.username} (accounts: ${names.join(", ")})\n  rewrite: pass --account <name>`);
  const pkgPath = join(dir, "package.json"), pkg = readJson(pkgPath);
  const slug = slugify(nameFlag ?? pkg?.name ?? basename(dir));
  if (!slug) throw new Error(`E_INPUT: no usable project name from ${nameFlag ? "--name" : pkg ? "package.json" : "the directory name"}\n  rewrite: pass --name <slug>`);
  const fullName = `@${account.name}/${slug}`;
  let app = await graphql(`query ($fullName: String!) { app { byFullName(fullName: $fullName) { id fullName } } }`, { fullName })
    .then(d => d.app.byFullName, e => { if (/does not exist/i.test(e.message)) return null; throw e; });
  let created = false;
  if (!app) {
    if (!yes) { const a = await ask(`Create the Expo project ${fullName}? [Y/n] `); if (a === null) throw new Error(`E_INPUT: not a terminal: pass --yes to create the Expo project ${fullName}`); if (a && !/^y/i.test(a)) { console.log("canceled"); return 1; } }
    const lookup = () => graphql(`query ($fullName: String!) { app { byFullName(fullName: $fullName) { id fullName } } }`, { fullName }).then(d => d.app.byFullName, () => null);
    try { app = (await graphql(`mutation ($appInput: AppInput!) { app { createApp(appInput: $appInput) { id fullName } } }`, { appInput: { accountId: account.id, projectName: slug } })).app.createApp; }
    catch (error) {
      // The Expo API commits the project before its after-commit triggers (analytics) run: when one of those fails, the
      // app exists all the same. Confirm by name before giving up (a local Expo API has no analytics backend, for instance).
      app = await lookup();
      if (!app) throw error;
      console.error(`warning: the Expo API reported an error after creating ${fullName}: ${error.message.split("\n")[0]}`);
    }
    created = true;
  }
  if (!pkg) writeFileSync(pkgPath, JSON.stringify({ name: slug, version: "0.1.0", private: true }, null, 2) + "\n");
  mkdirSync(join(dir, "snapback"), { recursive: true });
  writeFileSync(hosting, JSON.stringify({ projectId: app.id, fullName: app.fullName, expoApi: expoApiUrl(), linkedBy: me.username, linkedAt: new Date().toISOString() }, null, 2) + "\n");
  console.log(`${created ? "created" : "linked"} ${app.fullName} (Expo project ${app.id}) → ${relative(dir, hosting)}${pkg ? "" : ` and package.json (name ${slug})`}\nnext: snapback4 deploy --hosted`);
  return 0;
}

export async function graphql(query, variables) {
  // redirect: "error", as the package's other fetches: `expo-session` is a custom header that fetch would forward to
  // another origin on a redirect (it strips `authorization` only). A redirect of the Expo API is an error here.
  const headers = { "content-type": "application/json", ...sessionHeaders() };
  let r;
  try { r = await fetch(`${expoApiUrl()}/graphql`, { method: "POST", redirect: "error", headers, body: JSON.stringify({ query, variables }) }); }
  catch (error) { throw new Error(`E_EXPO_API: cannot reach ${expoApiUrl()} (${error.cause?.code ?? error.cause?.message ?? error.message})\n  rewrite: check the network${process.env.SB_EXPO_API_URL ? " and SB_EXPO_API_URL" : ""}, then retry`); }
  const json = await r.json().catch(() => ({}));
  if (!r.ok || json.errors?.length) throw new Error(`E_EXPO_API: ${json.errors?.[0]?.message ?? `${r.status} ${r.statusText}`}`);
  return json.data;
}

// @ref LLP 3000.044#2 — the Expo API issues a short-lived token for one project and one environment; the hosting verifies it.
// Tokens are cached until a few minutes before they expire (one Expo API call per hour per app and environment).
// The cache key carries a short hash of the Expo credential (never the credential): a logout or another login
// never reuses a token minted for someone else, and sessionHeaders() refuses first when nobody is logged in.
const cachePath = () => join(expoHome(), "snapback-hosting-tokens.json");
const credentialHash = () => { const h = sessionHeaders(); return createHash("sha256").update(h.authorization?.slice("Bearer ".length) ?? h["expo-session"]).digest("hex").slice(0, 16); };
// scope: "environment" (the default) or "app", which also deletes the whole app (the Expo API issues it to account admins).
export async function accessToken({ appId, environment, scope = "environment", fresh = false }) {
  const key = `${expoApiUrl()} ${appId} ${environment}${scope === "app" ? " app" : ""} ${credentialHash()}`;
  let cache = {};
  try { cache = JSON.parse(readFileSync(cachePath(), "utf8")); } catch { /* no cache yet */ }
  for (const [k, v] of Object.entries(cache)) if (!(Date.parse(v?.expiresAt) > Date.now())) delete cache[k];   // expired entries go
  const hit = cache[key];
  if (!fresh && hit && Date.parse(hit.expiresAt) - Date.now() > 5 * 60_000) return hit;
  const data = await graphql(`mutation ($appId: ID!, $environment: String!, $scope: SnapbackAccessTokenScope) {
    snapbackDeployments { createAccessToken(appId: $appId, environment: $environment, scope: $scope) { appName environment controlPlaneUrl token expiresAt } } }`,
    { appId, environment, scope: scope === "app" ? "APP" : "ENVIRONMENT" });
  const token = data.snapbackDeployments.createAccessToken;
  cache[key] = token;
  mkdirSync(expoHome(), { recursive: true });
  writeFileSync(cachePath(), JSON.stringify(cache, null, 2), { mode: 0o600 });
  return token;
}

// A client of the control plane for one app and one environment, with the Expo API's token.
export async function hostedClient({ dir = process.cwd(), appId: explicitAppId, environment = "production", scope = "environment", controlPlaneUrl: urlOverride } = {}) {
  const appId = projectId(dir, explicitAppId);
  let t = await accessToken({ appId, environment, scope });
  const url = urlOverride ?? process.env.SB_CONTROL_PLANE_URL ?? t.controlPlaneUrl;
  // One fresh token on a 401, then E_AUTH: an audience or clock mismatch never loops (D7). A dropped connection
  // is retried for a GET only: a POST or DELETE sent twice could start a second release or delete twice.
  const api = async (method, path, body, headers = {}, retried = false) => {
    let r;
    for (let i = 0; ; i++) {
      try { r = await fetch(`${url}/v1${path}`, { method, body, redirect: "error", headers: { authorization: `Bearer ${t.token}`, ...headers } }); break; }
      catch (error) {
        const redirected = /redirect/i.test(error.cause?.message ?? "");
        if (!redirected && method === "GET" && i < 5) { await new Promise(res => setTimeout(res, 2000)); continue; }
        throw new Error(`E_NETWORK: ${redirected ? `the control plane at ${url} answered with a redirect, which the CLI does not follow with a token` : `cannot reach the control plane at ${url} (${error.cause?.code ?? error.cause?.message ?? error.message})`}\n  rewrite: check the network${process.env.SB_CONTROL_PLANE_URL ? " and SB_CONTROL_PLANE_URL" : ""}, then retry; "snapback4 status --hosted" says whether a release is in progress`);
      }
    }
    if (r.status === 401) {
      if (retried) throw new Error(`E_AUTH: the control plane at ${url} refuses the token the Expo API issued for ${appId}/${environment}\n  rewrite: check this machine's clock, then "snapback4 whoami --hosted"; if it persists, the Expo API and the control plane disagree about the project`);
      t = await accessToken({ appId, environment, scope, fresh: true });
      return api(method, path, body, headers, true);
    }
    const text = await r.text();
    let json = null; try { json = JSON.parse(text); } catch { /* an error page of the ingress, not JSON */ }
    // A 500 carries only a request id (the control plane logs the cause under it): show it, for support.
    if (!r.ok) throw Object.assign(new Error(`${json?.error ?? json?.message ?? `${r.status} ${r.statusText}${json === null && text ? `: ${text.replace(/<[^>]*>/g, " ").replace(/\s+/g, " ").trim().slice(0, 120)}` : ""}`}${json?.requestId ? ` (request ${json.requestId})` : ""}`), { status: r.status, body: json ?? text });
    if (json === null) throw Object.assign(new Error(`the control plane answered ${r.status} without JSON`), { status: r.status, body: text });
    return json;
  };
  return { api, appId, app: t.appName, env: t.environment, url, base: `/apps/${t.appName}/envs/${t.environment}`, token: () => t.token };
}

// Server-provided text goes through clean() before the terminal: no C0/C1 control character except tab and newline
// (a logged request body could otherwise move the cursor or write the clipboard through an escape sequence).
export const clean = s => String(s ?? "").replace(/[\x00-\x08\x0b-\x1f\x7f-\x9f]/g, "");
const when = s => s ? new Date(s).toISOString().replace("T", " ").slice(0, 19) + "Z" : "-";
const short = h => h ? h.slice(0, 12) : "-";
const table = (rows, cols) => {
  const data = rows.filter(r => typeof r !== "string");
  const w = cols.map(([h, f]) => Math.max(h.length, ...data.map(r => clean(f(r)).length)));
  console.log(cols.map(([h], i) => h.padEnd(w[i])).join("  "));
  for (const r of rows) console.log(typeof r === "string" ? r : cols.map(([, f], i) => clean(f(r)).padEnd(w[i])).join("  "));
};
// Sizes and usage, as the control plane gives them (bytes, millicores): `info`, `status` and the end of a deploy.
const bytes = b => b == null ? "-" : b >= 1024 ** 3 ? `${+(b / 1024 ** 3).toFixed(1)} GiB` : `${Math.round(b / 1024 ** 2)} MiB`;
const vcpu = mc => `${+(mc / 1000).toFixed(2)} vCPU`;
// The developer sees the requested CPU and the region; the CPU limit and the placement are platform details (2026-11-18).
export const describeSize = z => !z ? "-" : `${z.name}: ${vcpu(z.cpuMillis)}, ${bytes(z.memoryBytes)} memory, ${bytes(z.diskBytes)} disk`;
const where = p => p?.region ?? "-";
const span = sec => sec >= 3600 ? `${Math.floor(sec / 3600)} h ${String(Math.round((sec % 3600) / 60)).padStart(2, "0")} min` : `${Math.round(sec / 60)} min`;
export function formatInfo(i) {
  const u = i.usage, z = i.size;
  const state = i.phase === "Deleted" ? "deleted" : i.state?.awake ? (i.state.idle ? "awake, idle (no request lately)" : "awake") : i.state?.awake === false ? "asleep (the next request wakes it)" : "-";
  const lines = [`${i.app}/${i.env}`,
    `  URL       ${i.publicUrl ?? (i.phase === "Deleted" ? "(deleted)" : "-")}`,
    `  Region    ${where(i.placement)}`,
    `  Size      ${describeSize(z)}`,
    `  State     ${i.phase}, release ${i.live_release ?? "-"}, ${state}`];
  if (!u || u.error) { lines.push(`  Usage     unavailable${u?.error ? ` (${u.error})` : ""}`); return clean(lines.join("\n")); }
  lines.push(`  Usage     last 24 h, awake ${span(u.awakeSeconds)} of it (one sample every ${u.sampleSeconds} s while awake)`);
  if (!u.awakeSeconds) { lines.push("            no sample: the environment slept the whole time"); return clean(lines.join("\n")); }
  // Each value with its share of the size: "238 MiB (46%)".
  const stat = (o, f, size) => ["min", "avg", "max"].map(k => o?.[k] == null ? "-" : `${f(o[k])}${size ? ` (${Math.round(o[k] / size * 100)}%)` : ""}`);
  const rows = [["", "min", "avg", "max", "size"],   // z may be null: a deleted environment keeps its samples for a while
    ["CPU", ...stat(u.cpu, mc => `${Math.round(mc)}m`, z?.cpuMillis), z?.cpuMillis != null ? `${z.cpuMillis}m` : "-"],
    ["Memory", ...stat(u.memory, bytes, z?.memoryBytes), bytes(z?.memoryBytes)],
    ["Disk", ...stat(u.disk, bytes, z?.diskBytes), bytes(z?.diskBytes)]];
  const w = rows[0].map((_, col) => Math.max(...rows.map(r => r[col].length)));
  for (const r of rows) lines.push(`    ${r.map((x, col) => col === 0 || col === 4 ? x.padEnd(w[col]) : x.padStart(w[col])).join("   ")}`.trimEnd());
  return clean(lines.join("\n"));
}
const detail = d => d ? Object.entries(typeof d === "string" ? JSON.parse(d) : d).map(([k, v]) => `${k}=${String(v).slice(0, 90)}`).join(" ") : "";

// Follows a release (deployment or rollback) on the control plane: one line per finished step, one line every
// 15 s without news, Ctrl-C and --timeout only stop watching. Returns { code, d } (code 0 = live).
async function follow(c, id, at, { timeoutMin = 30, what = "deployment", errorCode = "E_DEPLOY" } = {}) {
  const deadline = Date.now() + timeoutMin * 60_000;
  const onInt = () => { console.error(`\ninterrupted: ${what} ${id} continues on the control plane; follow it with "snapback4 status --hosted" or "snapback4 releases --hosted"`); process.exit(130); };
  process.once("SIGINT", onInt);
  try {
    for (let shown = 0, queued = null, lastPrint = Date.now(); ;) {
      const d = await c.api("GET", `/deployments/${id}`);
      const before = shown, beforeQueued = queued;
      if (d.status === "queued" && d.queue_position !== queued) { queued = d.queue_position; console.log(`${at()}  queued: position ${queued}`); }
      for (; shown < d.steps.length && d.steps[shown].status !== "running"; shown++) {
        const s = d.steps[shown];
        console.log(clean(`${at()}  ${s.status === "done" ? "✓" : s.status === "abandoned" ? "↻" : "✗"} ${s.name} (${((s.ms ?? 0) / 1000).toFixed(1)} s)${s.detail ? `: ${s.detail}` : ""}`));
      }
      if (shown !== before || queued !== beforeQueued) lastPrint = Date.now();
      else if (Date.now() - lastPrint > 15_000) { const running = d.steps.find(s => s.status === "running"); console.log(clean(`${at()}  … still ${d.status}${running ? ` at ${running.name}` : ""}${d.status === "queued" ? ` (position ${d.queue_position})` : ""}`)); lastPrint = Date.now(); }
      if (Date.now() > deadline && d.status !== "live" && d.status !== "failed") {
        console.error(`\nE_TIMEOUT: ${what} ${id} is still ${d.status} after ${timeoutMin} min; it continues on the control plane\n  rewrite: snapback4 status --hosted, or --timeout <minutes>`);
        return { code: 1, d };
      }
      if (d.status === "live") return { code: 0, d };
      if (d.status === "failed") { console.error(clean(`\n${errorCode}: ${d.message}`)); return { code: 1, d }; }
      await new Promise(r => setTimeout(r, 1000));
    }
  } finally { process.off("SIGINT", onInt); }
}

async function deploy(c, dir, binary, { timeoutMin = 30 } = {}) {
  const t0 = Date.now(), at = () => `${((Date.now() - t0) / 1000).toFixed(1)}s`.padStart(7);
  console.log(`${at()}  → ${c.app}/${c.env} (${c.url})`);
  // The same check as a local deploy, before anything leaves the machine: a refusal costs nothing.
  console.log(`${at()}  ${execFileSync(binary(), ["check"], { cwd: dir, encoding: "utf8" }).split("\n")[0]}`);
  // COPYFILE_DISABLE: macOS tar would add AppleDouble ._ files. The binary's own state (`.snapback4/`) sits at the
  // project root, outside the two paths packed here; `snapback/generated` is rebuilt by the build.
  const source = execFileSync("tar", ["czf", "-", "--no-xattrs", "--exclude=snapback/generated", "snapback", "package.json"],
    { cwd: dir, env: { ...process.env, COPYFILE_DISABLE: "1" }, maxBuffer: 64 << 20 });
  console.log(`${at()}  source: ${(source.length / 1024).toFixed(1)} KB (snapback/ + package.json)`);
  const accepted = await c.api("POST", `${c.base}/deployments`, source, { "content-type": "application/gzip" }), { id } = accepted;
  console.log(`${at()}  deployment ${id} → ${c.app}/${c.env}${accepted.firstRelease ? " (new environment)" : ""}`);
  const { code, d } = await follow(c, id, at, { timeoutMin, what: "deployment", errorCode: "E_DEPLOY" });
  if (code) return code;
  const pub = d.publicUrl ?? `(no public domain configured: ${d.hostname})`;
  console.log(clean(`\nLive: ${c.app}/${c.env}, Snapback release ${d.snapback_release}, source ${short(d.source_hash)}\n  URL      ${pub}\n  Region   ${where(d.placement)}\n  Size     ${describeSize(d.size)}\n  Client   createClient({ url: "${d.publicUrl ?? d.url}" }) in src/client.ts; an Expo app: EXPO_PUBLIC_SNAPBACK_URL=${d.publicUrl ?? d.url}\n${nextVerbs(accepted.firstRelease)}`));
  return 0;
}

// The history outlives the environment (delete keeps it): after a delete, release numbers start again at 1.
// Newest first, a line marks each deletion of the app, above the rows of that earlier life.
export function releaseRows(releases, deletedAt = []) {
  const deletions = [...deletedAt].sort().reverse(), rows = [];
  for (const r of releases) {
    while (deletions.length && deletions[0] > r.created_at) rows.push(`── app deleted ${when(deletions.shift())}; below, an earlier life of the environment (its own release numbers) ──`);
    rows.push(r);
  }
  return rows;
}

// After a deploy or a rollback: the verbs that look at the environment, the first time with a word on each.
export const nextVerbs = first => first
  ? `  Next     snapback4 status --hosted      phase, release, URL
           snapback4 logs --hosted        the server log (--tail N, --since 10m, --all)
           snapback4 activity --hosted    deploys, wakes, sleeps and their causes
           snapback4 releases --hosted    the history; rollback --hosted --to N goes back
           snapback4 info --hosted        CPU, memory and disk over the last 24 h`
  : `  Next     snapback4 status | logs | activity | releases | info --hosted`;

export const HOSTED_VERBS = ["init", "deploy", "releases", "rollback", "status", "info", "activity", "logs", "envs", "delete", "whoami"];
export function hostedUsage() {
  return `snapback4 <verb> --hosted: a backend hosted by Expo (log in with "eas login" or "npx expo login" first)
  init --hosted [dir] [--account NAME] [--name SLUG] [--yes]   link the project to an Expo app: snapback/hosting.json
  deploy --hosted [dir] [--env production]       check, upload snapback/ + package.json, follow the deployment
  releases --hosted [--env production]           the history of the environment
  rollback --hosted --to N [--env production]    back to release N (followed like a deploy)
  status --hosted [--json]                       phase, release, region, size, public URL (--json: the raw record)
  info --hosted [--json]                         region, size, state, CPU/memory/disk min/avg/max over the last 24 h
  activity | logs | envs --hosted                the events, the server log, the environments
  delete --hosted                                the whole app, every environment
  whoami --hosted                                the Expo project, the environment, the control plane
  --app-id <uuid> overrides snapback/hosting.json (and expo.extra.eas.projectId of app.json)`;
}

// argv: the verb and its arguments, without "--hosted". binary: a function giving the path of the Rust snapback4,
// called by deploy only (the local check), so the other verbs work without the platform package.
export async function runHosted(argv, binary) {
  const [verb, ...rest] = argv;
  const flag = (name, fallback) => {   // --name <value>; a flag without its value is refused, not defaulted
    const i = rest.indexOf(`--${name}`); if (i < 0) return fallback;
    const v = rest[i + 1]; if (v === undefined || v.startsWith("--")) throw new Error(`E_INPUT: --${name} needs a value\n  rewrite: --${name} <value>`);
    return v;
  };
  const minutes = () => { const v = flag("timeout", "30"), n = Number(v); if (!Number.isInteger(n) || n < 1) throw new Error(`E_INPUT: --timeout needs a whole number of minutes, not "${v}"\n  rewrite: --timeout 30`); return n; };
  const positional = rest.filter((a, i) => !a.startsWith("--") && !(i > 0 && rest[i - 1].startsWith("--") && ["env", "to", "app-id", "account", "name", "timeout", "tail", "since"].includes(rest[i - 1].slice(2))));
  if (!HOSTED_VERBS.includes(verb) || rest.includes("--help")) { console.log(hostedUsage()); return rest.includes("--help") || HOSTED_VERBS.includes(verb) ? 0 : 2; }
  const dir = resolve(positional[0] ?? ".");
  if (verb === "init") return init(dir, { account: flag("account"), name: flag("name"), yes: rest.includes("--yes"), force: rest.includes("--force") });
  // `delete` removes the whole app: an app-scoped token, which the Expo API gives to the admins of the account.
  const c = await hostedClient({ dir, appId: flag("app-id"), environment: flag("env", "production"), scope: verb === "delete" ? "app" : "environment" });
  const json = rest.includes("--json"), out = (data, text) => console.log(json ? JSON.stringify(data, null, 2) : clean(text()));
  if (verb === "whoami") {
    const qt = await c.api("GET", `/apps/${c.app}/quota`).catch(() => null);
    out({ projectId: c.appId, app: c.app, env: c.env, controlPlane: c.url, expoApi: expoApiUrl(), quota: qt }, () => `Expo project ${c.appId} (${basename(dir)}) → ${c.app}/${c.env} on ${c.url}\n  Expo     ${expoApiUrl()}${qt?.summary ? `\n  apps     ${qt.summary}: ${qt.apps.join(", ") || "none yet"} (account ${qt.account})` : ""}`);
  }
  else if (verb === "deploy") return deploy(c, dir, binary, { timeoutMin: minutes() });
  else if (verb === "status") {
    const s = await c.api("GET", c.base);
    if (rest.includes("--json")) console.log(JSON.stringify(s, null, 2));
    else {
      const pub = s.publicUrl;   // the control plane builds it from its domain (null without one)
      const busy = s.busy ? ` (busy: ${s.busy_release ? `release ${s.busy_release}` : "rollback"}${s.operator?.step ? ` at ${s.operator.step}` : ""})` : "";
      console.log(clean(`${c.app}/${c.env}: ${s.phase}${busy}, release ${s.live_release ?? "-"}, source ${short(s.live_source_hash)}\n  URL      ${pub ?? (s.phase === "Deleted" ? "(deleted)" : `(no public domain configured: ${s.hostname})`)}\n  Region   ${where(s.placement)}\n  Size     ${s.sizeSpec ? describeSize(s.sizeSpec) : s.size ?? "-"}\n  Awake    ${s.phase === "Deleted" ? "-" : s.operator?.awake ?? "-"}, updated ${when(s.updated_at)}`));
    }
  }
  else if (verb === "info") {
    const i = await c.api("GET", `${c.base}/info`);
    out(i, () => formatInfo(i));
  }
  else if (verb === "logs") {
    // The control plane hides the platform's own lines and keeps the last 100 of the rest;
    // --all shows the raw log, --since 10m|2h|1d|<time> and --tail N narrow it.
    const q = new URLSearchParams();
    const tail = flag("tail"), since = flag("since");
    if (tail) q.set("tail", tail);
    if (since) q.set("since", since);
    if (rest.includes("--all")) q.set("all", "1");
    const r = await c.api("GET", `${c.base}/logs${q.size ? `?${q}` : ""}`);
    if (json) console.log(JSON.stringify(r, null, 2));
    else { console.log(clean(r.logs)); if (r.hidden) console.error(`(${r.hidden} platform line${r.hidden > 1 ? "s" : ""} hidden; --all shows them)`); }
  }
  else if (verb === "envs" && json) console.log(JSON.stringify((await c.api("GET", `/apps/${c.app}/envs`)).envs, null, 2));
  else if (verb === "envs") table((await c.api("GET", `/apps/${c.app}/envs`)).envs, [["ENV", e => e.name], ["PHASE", e => e.phase], ["RELEASE", e => e.live_release ?? "-"], ["HOST", e => e.hostname]]);
  else if (verb === "releases") {
    const [env, { releases, deleted_at = [] }] = await Promise.all([c.api("GET", c.base), c.api("GET", `${c.base}/releases`)]);
    const current = releases.find(r => r.status === "live" && r.snapback_release === env.live_release)?.id;   // the row that put the live release there
    out(releases, () => { table(releaseRows(releases, deleted_at), [
      ["WHEN", r => when(r.created_at)], ["RELEASE", r => `${r.snapback_release ?? "-"}${r.id === current ? " *" : ""}`], ["STATUS", r => r.status], ["SOURCE", r => short(r.source_hash)],
      ["SNAPBACK4", r => r.snapback4_version ?? "-"], ["RESULT", r => r.kind === "rollback" ? `rollback → ${r.rollback_to}` : r.apply_result ?? "-"], ["BY", r => r.actor], ["DEPLOYMENT", r => r.id]]);
      return "* = the release serving now"; });
  }
  else if (verb === "activity" && json) console.log(JSON.stringify((await c.api("GET", `${c.base}/events`)).events, null, 2));
  else if (verb === "activity") table((await c.api("GET", `${c.base}/events`)).events, [
    ["WHEN", e => when(e.at)], ["EVENT", e => e.kind], ["BY", e => e.actor], ["DETAIL", e => detail(e.data)]]);
  else if (verb === "rollback") {
    const to = Number(flag("to"));
    if (!Number.isInteger(to) || to < 1) { console.error("E_INPUT: rollback --hosted needs --to N"); return 2; }
    // A rollback is a release of kind rollback on the control plane: followed like a deployment.
    const t0 = Date.now(), at = () => `${((Date.now() - t0) / 1000).toFixed(1)}s`.padStart(7);
    const { id } = await c.api("POST", `${c.base}/rollback`, JSON.stringify({ to }), { "content-type": "application/json" });
    console.log(`${at()}  rollback ${id} → ${c.app}/${c.env}, back to release ${to}`);
    const { code, d } = await follow(c, id, at, { timeoutMin: minutes(), what: "rollback", errorCode: "E_ROLLBACK" });
    if (code) return code;
    console.log(`\nrelease ${d.snapback_release} is live again (${c.app}/${c.env})`);
    return 0;
  }
  else if (verb === "delete") {
    const envs = (await c.api("GET", `/apps/${c.app}/envs`)).envs.filter(e => e.phase !== "Deleted");
    const what = envs.length ? `environment${envs.length > 1 ? "s" : ""} ${envs.map(e => e.name).join(", ")} and ${envs.length > 1 ? "their" : "its"} data (its server, its disk and its backups)` : "no live environment";
    console.log(clean(`delete ${c.app}: ${what} will be removed for good; the deployment history and the Expo project stay`));
    if (!rest.includes("--yes")) { const a = await ask(`Delete ${c.app}? [y/N] `); if (!a || !/^y/i.test(a)) { console.log("canceled (pass --yes to skip the question)"); return 1; } }
    const r = await c.api("DELETE", `/apps/${c.app}`);
    out(r, () => `deleted ${r.deleted}`);
  }
  return 0;
}
