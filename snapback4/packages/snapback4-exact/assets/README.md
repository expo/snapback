# Web Device Wasm Assets

Exact3 collects the files declared under `"web": { "assets": [...] }` in
`exact.json` and publishes each `<relpath>` at `/assets/snapback4-exact/<relpath>`:

- `assets/snapback4_device.js` -> `/assets/snapback4-exact/assets/snapback4_device.js`
- `assets/snapback4_device_bg.wasm` -> `/assets/snapback4-exact/assets/snapback4_device_bg.wasm`

Like `packages/snapback4/src/wasm/`, the compiled wasm artifacts are built, not
committed to git. Populate this directory before building an Exact3 web site or
packing this package:

```bash
# 1. Build the Snapback 4 web wasm device from snapback4/
bash ../../scripts/build-wasm.sh

# 2. Copy the built artifacts into packages/snapback4-exact/assets/
bun run sync-wasm
```

For synthetic asset-pipeline tests without the Rust `wasm32` toolchain, pass
`--synthetic`:

```bash
node scripts/sync-wasm.mjs --synthetic
```
