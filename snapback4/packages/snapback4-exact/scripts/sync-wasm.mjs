#!/usr/bin/env node
// Copies the built Snapback 4 web wasm device artifacts into
// packages/snapback4-exact/assets/ so Exact3's web.assets loader can fingerprint
// and publish them. Supports `--synthetic` for pipeline tests without a wasm build.
import { copyFileSync, existsSync, mkdirSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const pkgRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const assetsDir = join(pkgRoot, "assets");
const FILES = ["snapback4_device.js", "snapback4_device_bg.wasm"];

const synthetic = process.argv.includes("--synthetic");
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

const sourceDir = candidates.find((dir) =>
  FILES.every((file) => existsSync(join(dir, file))),
);

if (!sourceDir) {
  console.error(
    "sync-wasm: missing snapback4 web wasm artifacts.\n" +
      "Build them first from snapback4/ with:\n" +
      "  bash scripts/build-wasm.sh\n" +
      "Or pass --synthetic to write minimal valid placeholders for asset-pipeline tests.",
  );
  process.exit(1);
}

for (const file of FILES) {
  copyFileSync(join(sourceDir, file), join(assetsDir, file));
}
console.log(`sync-wasm: copied ${FILES.join(", ")} from ${sourceDir} to ${assetsDir}`);
