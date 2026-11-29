#!/usr/bin/env node
// Populates gitignored Snapback 4 web wasm device artifacts in
// packages/snapback4-exact/assets/ so Exact3's web.assets loader can
// fingerprint and publish them.
//
// Modes:
//   (default)     Copy from ../snapback4/{dist,src}/wasm if present, otherwise
//                 build snapback4-device for wasm32-unknown-unknown + wasm-bindgen.
//   --build       Force a fresh cargo + wasm-bindgen build into assets/.
//   --dev         With a build, use cargo's dev profile instead of --profile wasm.
//   --no-build    Copy only; fail if prebuilt artifacts are absent.
//   --synthetic   Write minimal valid placeholders for asset-pipeline tests.
import { execFileSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const pkgRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const workspaceRoot = resolve(pkgRoot, "../..");
const assetsDir = join(pkgRoot, "assets");
const FILES = ["snapback4_device.js", "snapback4_device_bg.wasm"];

const argv = process.argv.slice(2);
const synthetic = argv.includes("--synthetic");
const forceBuild = argv.includes("--build");
const noBuild = argv.includes("--no-build");
const isDev = argv.includes("--dev");

mkdirSync(assetsDir, { recursive: true });

if (synthetic) {
  writeFileSync(
    join(assetsDir, "snapback4_device.js"),
    "export default async function init() { return {}; }\n",
    "utf8",
  );
  // Minimal valid wasm header (\0asm, version 1).
  writeFileSync(
    join(assetsDir, "snapback4_device_bg.wasm"),
    new Uint8Array([0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00]),
  );
  console.log(`sync-wasm: wrote synthetic assets into ${assetsDir}`);
  process.exit(0);
}

const candidates = [
  resolve(pkgRoot, "../snapback4/dist/wasm"),
  resolve(pkgRoot, "../snapback4/src/wasm"),
];

const sourceDir = !forceBuild
  ? candidates.find((dir) => FILES.every((file) => existsSync(join(dir, file))))
  : undefined;

if (sourceDir) {
  for (const file of FILES) {
    copyFileSync(join(sourceDir, file), join(assetsDir, file));
  }
  const bytes = statSync(join(assetsDir, "snapback4_device_bg.wasm")).size;
  console.log(`sync-wasm: copied ${FILES.join(", ")} from ${sourceDir} to ${assetsDir} (${bytes} bytes wasm)`);
  process.exit(0);
}

if (noBuild) {
  console.error(
    "sync-wasm: missing prebuilt snapback4 web wasm artifacts.\n" +
      "Run without --no-build to build them with cargo + wasm-bindgen,\n" +
      "or pass --synthetic for minimal asset-pipeline placeholders.",
  );
  process.exit(1);
}

function resolveWasmBindgen() {
  try {
    execFileSync("wasm-bindgen", ["--version"], { stdio: "ignore" });
    return "wasm-bindgen";
  } catch {
    const cargoBin = join(homedir(), ".cargo", "bin", "wasm-bindgen");
    if (existsSync(cargoBin)) return cargoBin;
    throw new Error(
      "sync-wasm: wasm-bindgen not found in PATH or ~/.cargo/bin.\n" +
        "Install wasm-bindgen-cli matching crates/snapback4-device/Cargo.toml, or pass --synthetic.",
    );
  }
}

const wasmBindgen = resolveWasmBindgen();
const profile = isDev ? "dev" : "wasm";
const profileDir = isDev ? "debug" : "wasm";

execFileSync(
  "cargo",
  [
    "build",
    "--manifest-path",
    join(workspaceRoot, "Cargo.toml"),
    "-p",
    "snapback4-device",
    "--target",
    "wasm32-unknown-unknown",
    "--no-default-features",
    "--features",
    "web",
    "--profile",
    profile,
  ],
  { stdio: "inherit" },
);

const builtWasm = join(
  workspaceRoot,
  "target",
  "wasm32-unknown-unknown",
  profileDir,
  "snapback4_device.wasm",
);
if (!existsSync(builtWasm)) {
  throw new Error(`sync-wasm: expected compiled wasm at ${builtWasm}, but it does not exist`);
}

execFileSync(
  wasmBindgen,
  [
    "--target",
    "web",
    "--out-dir",
    assetsDir,
    "--out-name",
    "snapback4_device",
    builtWasm,
  ],
  { stdio: "inherit" },
);

// Keep only the two published runtime assets alongside README.md.
for (const extra of [
  "snapback4_device.d.ts",
  "snapback4_device_bg.wasm.d.ts",
  ".gitignore",
  "package.json",
]) {
  rmSync(join(assetsDir, extra), { force: true });
}

const outWasm = join(assetsDir, "snapback4_device_bg.wasm");
const header = readFileSync(outWasm).subarray(0, 4);
if (header[0] !== 0x00 || header[1] !== 0x61 || header[2] !== 0x73 || header[3] !== 0x6d) {
  throw new Error(`sync-wasm: ${outWasm} does not start with valid WebAssembly magic bytes`);
}
const bytes = statSync(outWasm).size;
console.log(`sync-wasm: built real web wasm (${profile}) into ${assetsDir} (${bytes} bytes wasm)`);
