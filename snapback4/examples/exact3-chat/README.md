# Exact3 Chat Example (`snapback4/examples/exact3-chat`)

End-to-end reference Exact3 Chat app backed by Snapback 4's existing [`apps/chat`](../../apps/chat) Quarry backend (`snapback/schema.q`), using the LLP 1198 seams:

- **Static schema export** (`snapback4 schema --format exact`) -> [`snapback/generated/chat.exact.json`](./snapback/generated/chat.exact.json)
- **Typed Contract UI** ([`app.contract`](./app.contract)) importing `Messages`, `SendResult`, `thread`, and `send` with bounded iteration (`messages.slice(0, 50)`) so Contract's termination check holds
- **Web package assets** via `snapback4-exact` (`exact.json` `web.assets`)
- **Deterministic verification** (`exact verify --sim-backend "snapback4 sim ..."`) over Snapback 4's frozen-clock simulator

## Commands

### 1. Regenerate the static Exact3 schema from `apps/chat`

```bash
snapback4 schema ../../apps/chat --format exact --out ./snapback/generated/chat.exact.json
```

### 2. Install `snapback4-exact` and populate wasm device assets

From `snapback4/packages/snapback4-exact`:

```bash
# With the wasm32 toolchain (after `bash ../../scripts/build-wasm.sh`):
bun run sync-wasm

# Or for asset-pipeline verification without compiling wasm:
node scripts/sync-wasm.mjs --synthetic
```

Then install dependencies in `snapback4/examples/exact3-chat`:

```bash
bun install
```

### 3. Run hostless authored tests and deterministic verification

```bash
exact test --json
exact verify --sim-backend "snapback4 sim ../../apps/chat --clock 1700000000000" --json
```

Expected verification result:
- Exit code `0` (`verified (hostless): 7 held, 0 false, 0 unknown`)
- `termination` holds (`messages.slice(0, 50)`)
- Receipt `provenance.external_sim` records `name: "snapback4-sim"`, `frozen_clock: true`, and Snapback 4's capability list.

### 4. Build for the web

Live web JS bundle (from your Exact3 checkout):

```bash
bun host/web/build.mjs /path/to/snapback4/examples/exact3-chat --out /tmp/exact3-chat-web-out
```

Static web asset publication (verifying `exact.json` `web.assets` under `/assets/snapback4-exact/assets/snapback4_device.{js,_bg.wasm}`):

```bash
exact --static-web build . --out /tmp/exact3-chat-static-out --json
```
