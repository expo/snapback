#!/usr/bin/env node
// Builds `snapback4-device` as a dynamic library, stages it into
// `packages/snapback4-exact/native/prebuilt/<target-triple>/`, computes its
// SHA-256 hex digest, and optionally writes `native.library.<target-triple>`
// in `exact.json` (LLP 1198 D2).
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { copyFileSync, existsSync, mkdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const pkgRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const workspaceRoot = resolve(pkgRoot, "../..");
const manifestPath = join(workspaceRoot, "Cargo.toml");
const exactJsonPath = join(pkgRoot, "exact.json");

const argv = process.argv.slice(2);
const isDev = argv.includes("--dev");
const writeManifest = argv.includes("--write-manifest");
const emitJson = argv.includes("--json");

function flagValue(flag) {
  const idx = argv.indexOf(flag);
  if (idx < 0) return undefined;
  const val = argv[idx + 1];
  if (!val || val.startsWith("--")) {
    throw new Error(`build-native: ${flag} requires a value`);
  }
  return val;
}

function hostTargetTriple() {
  const out = execFileSync("rustc", ["-vV"], { encoding: "utf8" });
  const match = out.match(/^host:\s+(\S+)/m);
  if (!match) {
    throw new Error("build-native: could not determine host target triple from `rustc -vV`");
  }
  return match[1];
}

function libraryFilename(target) {
  if (target.includes("apple-")) return "libsnapback4_device.dylib";
  if (target.includes("windows")) return "snapback4_device.dll";
  return "libsnapback4_device.so";
}

function sha256Hex(filePath) {
  const hash = createHash("sha256");
  hash.update(readFileSync(filePath));
  return hash.digest("hex");
}

function cargoEnvForTarget(target) {
  const env = { ...process.env };
  if (target.includes("apple-ios")) {
    if (!env.IPHONEOS_DEPLOYMENT_TARGET) {
      env.IPHONEOS_DEPLOYMENT_TARGET = "16.4";
    }
    // Let rustc/cc pick each target's SDK (host build scripts need macOS SDK;
    // target crates need iPhoneOS / iPhoneSimulator SDK).
    delete env.SDKROOT;
  }
  return env;
}

const explicitTarget = flagValue("--target");
const targetTriple = explicitTarget ?? hostTargetTriple();
const urlBase = flagValue("--url-base");
const profile = isDev ? "debug" : "release";

const cargoArgs = [
  "build",
  "--manifest-path",
  manifestPath,
  "-p",
  "snapback4-device",
  ...(isDev ? ["--profile", "dev"] : ["--release"]),
  ...(explicitTarget ? ["--target", explicitTarget] : []),
];

execFileSync("cargo", cargoArgs, {
  stdio: emitJson ? "pipe" : "inherit",
  env: cargoEnvForTarget(targetTriple),
});

const libName = libraryFilename(targetTriple);
const builtPath = explicitTarget
  ? join(workspaceRoot, "target", explicitTarget, profile, libName)
  : join(workspaceRoot, "target", profile, libName);

if (!existsSync(builtPath)) {
  throw new Error(`build-native: expected compiled library at ${builtPath}, but it does not exist`);
}

const prebuiltDir = join(pkgRoot, "native", "prebuilt", targetTriple);
mkdirSync(prebuiltDir, { recursive: true });
const stagedPath = join(prebuiltDir, libName);
copyFileSync(builtPath, stagedPath);

if (process.platform === "darwin" && targetTriple.includes("apple-")) {
  execFileSync("install_name_tool", ["-id", `@rpath/${libName}`, stagedPath], {
    stdio: "pipe",
  });
  execFileSync("codesign", ["--force", "--sign", "-", stagedPath], {
    stdio: "pipe",
  });
}

const sha256 = sha256Hex(stagedPath);
const bytes = statSync(stagedPath).size;
const url = urlBase
  ? `${urlBase.replace(/\/+$/, "")}/${targetTriple}/${libName}`
  : `file://${stagedPath}`;

if (writeManifest) {
  const exactJson = JSON.parse(readFileSync(exactJsonPath, "utf8"));
  if (!exactJson.native || typeof exactJson.native !== "object") {
    throw new Error(`build-native: ${exactJsonPath} is missing a "native" object`);
  }
  if (!exactJson.native.library || typeof exactJson.native.library !== "object") {
    exactJson.native.library = {};
  }
  exactJson.native.library[targetTriple] = { url, sha256 };
  writeFileSync(exactJsonPath, `${JSON.stringify(exactJson, null, 2)}\n`, "utf8");
}

const result = {
  target: targetTriple,
  profile: isDev ? "dev" : "release",
  artifact: stagedPath,
  bytes,
  sha256,
  url,
  manifestUpdated: writeManifest,
};

if (emitJson) {
  console.log(JSON.stringify(result, null, 2));
} else {
  console.log(`build-native: ${targetTriple} (${result.profile})`);
  console.log(`  artifact: ${stagedPath} (${bytes} bytes)`);
  console.log(`  sha256:   ${sha256}`);
  console.log(`  url:      ${url}`);
  if (writeManifest) {
    console.log(`  updated:  ${exactJsonPath}`);
  }
}
