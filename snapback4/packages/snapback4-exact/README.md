# `snapback4-exact`

Web driver and Exact3 package-asset integration for Snapback 4 backends (LLP 1198).

## What this package provides

- **`exact.json`** declares `web.assets` for the Snapback 4 browser wasm device
  (`assets/snapback4_device.js` and `assets/snapback4_device_bg.wasm`), which
  Exact3 fingerprints and publishes at
  `/assets/snapback4-exact/assets/snapback4_device_bg.wasm` and
  `/assets/snapback4-exact/assets/snapback4_device.js`.
- **`createExactSnapback`** configures `webDevice` from `snapback4/web` with the
  published Exact3 asset URL and exposes `dispatchSource`, `dispatchMutation`,
  `normalizeRead`, `normalizeWrite`, `link`, and `close`.
- **`normalizeRead` / `normalizeWrite`** map Snapback 4's `Read<T>` (5 states:
  `loading`, `present`, `partial`, `absent`, `denied`) and `Write<R>` (3 states:
  `pending`, `sent`, `failed`) into flat Contract-friendly records.

## End-to-end workflow

### 1. Export a static Exact3 schema from your Snapback 4 backend

```bash
snapback4 schema --format exact --out ./schema.exact.json
```

### 2. Import shapes, sources, and mutations in Contract

```contract
use Note, notes_list, notes_create from "./schema.exact.json"

component App
  resource notes = notes_list(limit=20) as shape Note[]
  mutation created as shape Note
  action add(title: string)
    send created = notes_create(title=title)
  view
    column
      for note in notes key=note.id
        text note.title
```

### 3. Build and sync the web wasm device assets

From `snapback4/`:

```bash
bash scripts/build-wasm.sh
cd packages/snapback4-exact && bun run sync-wasm
```

### 4. Wire the web driver

```ts
import { createExactSnapback } from "snapback4-exact";
import { api } from "./snapback/generated/api.js";

const driver = createExactSnapback({
  url: "http://127.0.0.1:4400",
  api,
  persona: "alice",
});

const read = await driver.dispatchSource("notes_list", { limit: 20 });
const write = await driver.dispatchMutation("notes_create", { title: "Ship web slice" });
```

Pass `wasmUrl` to override the default `/assets/snapback4-exact/assets/snapback4_device_bg.wasm` URL.

### 5. Verify deterministically against Snapback 4's frozen-clock simulator

```bash
exact verify --sim-backend "snapback4 sim ."
```

## Development

```bash
bun test
bun run typecheck
```
