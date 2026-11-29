// Workspace typecheck fallback for Snapback 4's built-on-demand wasm-bindgen
// glue (`packages/snapback4/src/wasm/snapback4_device.js`, gitignored until
// `scripts/build-wasm.sh` runs). Excluded from published package files.
declare module "*/wasm/snapback4_device.js" {
  export default function init(input?: unknown): Promise<unknown>;
  export class WebDevice {
    constructor(backend?: string | null, saved?: string | null);
    call(request: string): string;
    drain(): string;
    drain_chunk(): string;
    free(): void;
  }
}
