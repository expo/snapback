#!/usr/bin/env node
import { synopsis } from "./cli-usage.js";
// `npx snapback4 <verb>`: the Rust binary, found in the platform package
// installed beside this one, or named by SNAPBACK4_BIN, or built in this
// repository. The JavaScript here only finds and runs it, and the two live and
// die together: SIGINT, SIGTERM and SIGHUP to this wrapper are forwarded, and
// SIGKILL, which cannot be forwarded, still stops the binary: it is told this
// wrapper's PID (SNAPBACK4_SUPERVISOR_PID) and exits when its parent is gone
// (Linux: a checked kernel notification plus watchdog; Darwin: within 250 ms).
// Both this wrapper and the binary also observe npm above surviving shells. So a
// recorded PID of either stops the server; `GET /dev/status` reports both
// (`pid` is the binary, `wrapperPid` this wrapper), and so does the stderr line
// `SNAPBACK4_READY … url=… pid=… wrapperPid=…`.
import { watchParent } from "../dist/parent-lifetime.js";
import { spawn } from "node:child_process";
import { resolveBinary } from "../dist/resolve-binary.js";
import { fileURLToPath } from "node:url";
import { constants } from "node:os";
import { firstCheckWarnings } from "./upgrade-warnings.js";

if (process.argv[2] === "check" && !process.argv.includes("--help")) firstCheckWarnings();

if (process.argv[2] === "web-shell") {
  try { await (await import("./web-shell.js")).runWebShell(process.argv.slice(3)); }
  catch (error) { console.error(`E_INPUT at web-shell: ${error.message}\n  rewrite: export a static app, then run snapback4 web-shell dist --base /`); process.exit(2); }
  process.exit(0);
}

if (process.argv[2] === "day2-check") {
  try { process.exitCode = await (await import('./day2-check.js')).day2Check(process.argv.slice(3)); }
  catch (error) { console.error(`day2-check: ${error.message}`); process.exitCode = 2; }
} else if (process.argv[2] === "serve-check") {
  try {
    const presentation = process.argv.slice(3).filter(arg => ["--json", "--verbose", "--explain"].includes(arg));
    const args = process.argv.slice(3).filter(arg => !presentation.includes(arg)), options = {};
    if (args.includes("--help")) {
      console.log(`usage: ${synopsis("serve-check")}`);
      process.exit(0);
    }
    const keys = {"--deployment":"deployment", "--script":"script", "--up-ms":"upMs", "--timeout-ms":"timeoutMs", "--then":"then", "--then-timeout-ms":"thenTimeoutMs", "--stop-timeout-ms":"stopTimeoutMs"};
    for (let i = 0; i < args.length; i += 2) {
      const key = keys[args[i]];
      if (!key || args[i + 1] === undefined) throw Error("unknown/missing serve-check option; see --help");
      options[key] = key.endsWith("Ms") ? Number(args[i + 1]) : args[i + 1];
    }
    const {serveCheck} = await import("../dist/proof-serve-check.js");
    const report = await serveCheck(options);
    const {printProofReport} = await import("../dist/proof-report.js");
    printProofReport("serve-check", report, presentation); process.exitCode = report.commandCode !== undefined && report.commandCode !== 0 ? report.commandCode : report.ok ? 0 : 1;
  } catch (error) { if (process.argv.includes("--json")) console.log(JSON.stringify({ok:false,denied:{code:"E_SERVE_CHECK",message:error.message}})); else console.error(`E_SERVE_CHECK: ${error.message}`); process.exitCode = 2; }
} else {
// `snapback4 <verb> --hosted`: the backend hosted by Expo. The verbs are the local ones (deploy, releases,
// rollback) plus the hosted-only ones; the work is done by the control plane, not by the binary here,
// which deploy resolves for the local check before an upload (the other verbs need no platform package).
// @ref LLP 3000.044#1 — one CLI, the Expo login.
if (process.argv.includes("--hosted")) {
  const { runHosted } = await import("./hosted.js");
  try { process.exitCode = await runHosted(process.argv.slice(2).filter(arg => arg !== "--hosted"), resolveBinary); }
  catch (error) {
    // The control plane's answers get a stable code and a way out, like the local CLI's E_* messages.
    const code = { 409: "E_BUSY", 404: "E_NOT_FOUND", 503: "E_CAPACITY", 403: "E_FORBIDDEN" }[error.status];
    const hint = { E_BUSY: "follow it with `snapback4 status --hosted`, then retry",
      E_NOT_FOUND: "deploy first (`snapback4 deploy --hosted`), or check --app-id and --env",
      E_CAPACITY: "the region has no room for a new app right now: retry later",
      E_FORBIDDEN: "this Expo session cannot act on that app or environment: `snapback4 whoami --hosted`" }[code];
    console.error(error.message.startsWith("E_") ? error.message : `${code ?? "E_HOSTED"}: ${error.message}${hint ? `\n  rewrite: ${hint}` : ""}`);
    process.exitCode = 1;
  }
  process.exit();
}

let binary;
try { binary = resolveBinary(); }
catch (error) { console.error(error.message); process.exit(2); }
// Internal export helpers share the wrapper's kernel lease through fd 3.
const exportLease = process.argv[2] === "witness" && ["export-lease", "export-publish"].includes(process.argv[3]);
const child = spawn(binary, process.argv.slice(2), { stdio: exportLease ? ["inherit", "inherit", "inherit", 3] : "inherit", env: {
  ...process.env, SNAPBACK4_ACQUIRE_HELPER: fileURLToPath(new URL("./witness-acquire.js", import.meta.url)),
  SNAPBACK4_UPGRADE_HELPER: fileURLToPath(new URL("./upgrade.js", import.meta.url)),
  SNAPBACK4_WEB_HELPER: fileURLToPath(new URL("./witness-web.js", import.meta.url)),
  SNAPBACK4_SUPERVISOR_PID: String(process.pid),
} });
const handlers = new Map(["SIGINT", "SIGTERM", "SIGHUP"].map(signal => [signal, () => { try { child.kill(signal); } catch { /* gone */ } }]));
for (const [signal, handler] of handlers) process.on(signal, handler);
// `npx snapback4 dev` puts npm and `sh -c` above this wrapper. A SIGTERM to the
// npx PID kills npm and the shell but never reaches us, so the server would keep
// serving as an orphan. Our parent's death is the stop signal. (`process.ppid` is
// read once at startup, so probe the original parent instead.)
const unwatch = watchParent(() => { try { child.kill("SIGTERM"); } catch { /* gone */ } });
child.on("exit", (code, signal) => {
  unwatch();
  for (const [name, handler] of handlers) process.off(name, handler);
  if (signal) {
    // Restore the default disposition before re-raising. Some platforms do not
    // terminate on this call; never let their empty event loop report success.
    const status = 128 + (constants.signals[signal] ?? { SIGHUP: 1, SIGINT: 2, SIGTERM: 15 }[signal] ?? 1);
    setTimeout(() => process.exit(status), 100);
    try { process.kill(process.pid, signal); } catch { process.exit(status); }
    return;
  }
  process.exit(code ?? 1);
});

}
