# `snapback4-exact`

Web driver, native cdylib shim, and Exact3 package manifest for Snapback 4 backends (LLP 1198).

## What this package provides

- **`exact.json`** declares both:
  - **`web.assets`** for the Snapback 4 browser wasm device
    (`assets/snapback4_device.js` and `assets/snapback4_device_bg.wasm`), which
    Exact3 fingerprints and publishes at
    `/assets/snapback4-exact/assets/snapback4_device_bg.wasm` and
    `/assets/snapback4-exact/assets/snapback4_device.js`.
  - **`native`** metadata (`rust: "native/src/lib.rs"`, `class: "SnapbackNativeHandle"`,
    `link: "snapback4_device"`, `prewarmSafe: false`, and `library.<target>`) matching
    Exact3's multi-slot native package schema (`contract/cli/src/native/slot.rs`).
- **`createExactSnapback`** configures `webDevice` from `snapback4/web` with the
  published Exact3 asset URL and exposes `dispatchSource`, `dispatchMutation`,
  `normalizeRead`, `normalizeWrite`, `link`, and `close`.
- **`normalizeRead` / `normalizeWrite`** map Snapback 4's `Read<T>` (5 states:
  `loading`, `present`, `partial`, `absent`, `denied`) and `Write<R>` (3 states:
  `pending`, `sent`, `failed`) into flat Contract-friendly records.
- **`native/` (`snapback4-exact-native`)** provides a standalone Rust FFI shim
  (`SnapbackLibrary`, `SnapbackNativeHandle`) over `libsnapback4_device`'s C ABI
  (`sb4_engine_info`, `sb4_open`, `sb4_open_reason`, `sb4_call`, `sb4_free`, `sb4_close`)
  with explicit, idempotent `on_suspend(&mut self)` fencing (`0xdead10cc`-safe on iOS
  because `snapback4-device` sets `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE = true`).

## End-to-end workflow

### 1. Export a static Exact3 schema from your Snapback 4 backend

```bash
snapback4 schema --format exact --out ./schema.exact.json
```

### 2. Import shapes, sources, and mutations in Contract

```contract
use Messages, SendResult, thread, send from "./snapback/generated/chat.exact.json"

component ChatApp
  state draft = ""
  resource messages = thread(conversationId="conv-1") as shape Messages[] else empty()
  mutation sent as shape SendResult refreshes messages
  action sendMessage
    if draft != ""
      send sent = send(conversationId="conv-1", body=draft)
      draft = ""
  view
    column
      for msg in messages.slice(0, 50) key=msg.id
        text match msg.body { case some(v) => v, case none => "" }
```

See [`examples/exact3-chat`](../../examples/exact3-chat) for a complete runnable reference app.

### 3. Build and sync the web wasm device assets

From `snapback4/`:

```bash
bash scripts/build-wasm.sh
cd packages/snapback4-exact && bun run sync-wasm
```

### 4. Build the native `libsnapback4_device` dynamic library

From `packages/snapback4-exact/`:

```bash
# Release cdylib staged into native/prebuilt/<target-triple>/ with SHA-256:
bun run build-native

# Fast dev build (optionally updating exact.json native.library.<triple>):
node scripts/build-native.mjs --dev [--write-manifest] [--url-base https://...]
```

### 5. Wire the web driver

```ts
import { createExactSnapback } from "snapback4-exact";
import { api } from "./snapback/generated/api.js";

const driver = createExactSnapback({
  url: "http://127.0.0.1:4400",
  api,
  persona: "alice",
});

const read = await driver.dispatchSource("thread", { conversationId: "conv-1" });
const write = await driver.dispatchMutation("send", { conversationId: "conv-1", body: "Hello" });
```

Pass `wasmUrl` to override the default `/assets/snapback4-exact/assets/snapback4_device_bg.wasm` URL.

### 6. Verify deterministically against Snapback 4's frozen-clock simulator

```bash
exact verify --sim-backend "snapback4 sim ../../apps/chat --clock 1700000000000" --json
```

## Development

```bash
bun test
bun run typecheck
cargo build --manifest-path ../../Cargo.toml -p snapback4-device
cargo test --manifest-path native/Cargo.toml
```
