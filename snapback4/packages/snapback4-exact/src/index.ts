import { webDevice, type Persistence } from "snapback4/web";
import type { DeviceOpener } from "snapback4/local";
import type { Link, Read, ReadCut, Ready, Refusal, Write } from "snapback4/contract";

export type { DeviceOpener, Link, Persistence, Read, Refusal, Write };

/** Package name matching `package.json` and `exact.json`. */
export const PACKAGE_NAME = "snapback4-exact";

/** Package-relative paths declared in `exact.json` `web.assets`. */
export const WASM_GLUE_ASSET_PATH = "assets/snapback4_device.js";
export const WASM_ASSET_PATH = "assets/snapback4_device_bg.wasm";

/** Exact3 publishes package `web.assets` under `/assets/<package>/<relpath>` (LLP 1198 D3). */
export function publishedAssetUrl(relativePath: string, packageName = PACKAGE_NAME): string {
  return `/assets/${packageName}/${relativePath}`;
}

export const DEFAULT_WASM_GLUE_ASSET_URL = publishedAssetUrl(WASM_GLUE_ASSET_PATH);
export const DEFAULT_WASM_ASSET_URL = publishedAssetUrl(WASM_ASSET_PATH);

export interface ExactSnapbackOptions {
  /** Base URL of the Snapback 4 server, e.g. `http://127.0.0.1:4400`. */
  readonly url: string;
  /** Operation map keyed by operation name. */
  readonly api: Readonly<Record<string, unknown>>;
  /** Override the published wasm asset URL. Defaults to `DEFAULT_WASM_ASSET_URL`. */
  readonly wasmUrl?: string;
  /** Custom persistence provider for `webDevice` (defaults to IndexedDB). */
  readonly persist?: Persistence;
  /** Run the browser wasm device in a dedicated Web Worker. */
  readonly worker?: boolean;
  /** Development persona (`x-snapback-persona` header for loopback `dev` / `sim`). */
  readonly persona?: string;
  /** Bearer token for authenticated HTTP requests. */
  readonly token?: string;
  /** Injectable `fetch` implementation for tests or custom transports. */
  readonly fetch?: typeof fetch;
}

export type ExactReadStatus = "loading" | "present" | "partial" | "absent" | "denied";

export interface ExactReadState<T> {
  readonly status: ExactReadStatus;
  readonly data?: T;
  readonly complete: boolean;
  readonly fresh: boolean;
  readonly deniedCode?: string;
  readonly deniedMessage?: string;
}

export type ExactWriteStatus = "pending" | "sent" | "failed";

export interface ExactWriteState<R = unknown> {
  readonly status: ExactWriteStatus;
  readonly id: string;
  readonly seq?: number;
  readonly result?: R;
  readonly deniedCode?: string;
  readonly deniedMessage?: string;
}

export interface ExactMutationOptions {
  /** Caller-supplied retry-safe mutation id (defaults to a newly minted Crockford base32 id). */
  readonly id?: string;
}

export interface ExactSnapbackDriver {
  readonly wasmAssetUrl: string;
  readonly opener: DeviceOpener;
  readonly api: Readonly<Record<string, unknown>>;
  dispatchSource<T = unknown>(
    source: string,
    args?: Record<string, unknown>,
  ): Promise<ExactReadState<T>>;
  dispatchMutation<R = unknown>(
    mutation: string,
    args?: Record<string, unknown>,
    options?: ExactMutationOptions,
  ): Promise<ExactWriteState<R>>;
  readonly normalizeRead: typeof normalizeRead;
  readonly normalizeWrite: typeof normalizeWrite;
  link(): Link;
  close(): Promise<void>;
}

/** Normalize a Snapback 4 `Read<T>` union into a flat Contract-friendly record. */
export function normalizeRead<T>(read: Read<T>): ExactReadState<T> {
  if ("loading" in read) {
    return { status: "loading", complete: false, fresh: false };
  }
  if ("denied" in read) {
    return {
      status: "denied",
      complete: false,
      fresh: false,
      deniedCode: read.denied.code,
      deniedMessage: read.denied.message,
    };
  }
  return {
    status: read.existence,
    ...(read.data !== undefined ? { data: read.data } : {}),
    complete: read.complete,
    fresh: read.fresh,
  };
}

/** Normalize a Snapback 4 `Write<R>` union into a flat Contract-friendly record. */
export function normalizeWrite<R>(write: Write<R>): ExactWriteState<R> {
  switch (write.state) {
    case "pending":
      return { status: "pending", id: write.id };
    case "sent":
      return {
        status: "sent",
        id: write.id,
        seq: write.seq,
        ...(write.replayed !== true && write.result !== undefined ? { result: write.result } : {}),
      };
    case "failed":
      return {
        status: "failed",
        id: write.id,
        deniedCode: write.why.code,
        deniedMessage: write.why.message,
      };
  }
}

const CROCKFORD = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
let lastIdMs = -1;
let lastIdEntropy: Uint8Array | undefined;

function mintWriteId(now = Date.now()): string {
  const ms = Math.max(0, Math.min(Math.trunc(now), 0xffff_ffff_ffff));
  if (ms > lastIdMs || !lastIdEntropy) {
    const entropy = new Uint8Array(10);
    if (globalThis.crypto?.getRandomValues) {
      globalThis.crypto.getRandomValues(entropy);
    } else {
      for (let i = 0; i < entropy.length; i++) entropy[i] = Math.floor(Math.random() * 256);
    }
    lastIdMs = ms;
    lastIdEntropy = entropy;
  } else {
    for (let i = lastIdEntropy.length - 1; i >= 0; i--) {
      if (lastIdEntropy[i] === 255) continue;
      lastIdEntropy[i] = lastIdEntropy[i]! + 1;
      lastIdEntropy.fill(0, i + 1);
      break;
    }
  }
  let value = BigInt(lastIdMs);
  for (const byte of lastIdEntropy) value = (value << 8n) | BigInt(byte);
  let out = "";
  for (let i = 0; i < 26; i++) {
    out = CROCKFORD[Number(value & 31n)] + out;
    value >>= 5n;
  }
  return out;
}

function asRecord(value: unknown): Record<string, unknown> | undefined {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : undefined;
}

function extractRefusal(value: unknown): Refusal | undefined {
  const obj = asRecord(value);
  if (!obj) return undefined;
  const code = typeof obj.code === "string" && obj.code.length > 0 ? obj.code : undefined;
  const message = typeof obj.message === "string" && obj.message.length > 0 ? obj.message : undefined;
  if (!code || !message) return undefined;
  const family = typeof obj.family === "string" && obj.family.length > 0 ? obj.family : "refusal";
  return { code, family, message };
}

function classifyReadyRead<T>(json: Record<string, unknown>): Ready<T> {
  const data = json.data as T;
  const complete = json.complete !== false;
  const cut: ReadCut = json.cut === "meter" || json.cut === "words" ? json.cut : null;
  const fresh = json.fresh !== false;
  const next = json.next ?? null;
  const isEmpty = data === null || (Array.isArray(data) && data.length === 0);
  const existence = !isEmpty
    ? "present"
    : complete && cut === null && next == null
      ? "absent"
      : "partial";
  return {
    existence,
    data,
    complete,
    cut,
    fresh,
  } as Ready<T>;
}

function transportFailureMessage(error: unknown): string {
  if (error instanceof Error && error.message) return error.message;
  return "the request did not complete";
}

/**
 * Create the Exact3 web driver backed by Snapback 4's `webDevice` opener and
 * HTTP query/mutation transport.
 */
export function createExactSnapback(options: ExactSnapbackOptions): ExactSnapbackDriver {
  const baseUrl = options.url.replace(/\/+$/, "");
  const wasmAssetUrl = options.wasmUrl ?? DEFAULT_WASM_ASSET_URL;
  const opener = webDevice({
    wasm: wasmAssetUrl,
    ...(options.persist !== undefined ? { persist: options.persist } : {}),
    ...(options.worker !== undefined ? { worker: options.worker } : {}),
  });

  const doFetch: typeof fetch =
    options.fetch ??
    ((input, init) => {
      if (typeof globalThis.fetch !== "function") {
        throw new Error("snapback4-exact: global fetch is unavailable; pass options.fetch");
      }
      return globalThis.fetch(input, init);
    });

  let currentLink: Link = "online";
  let closed = false;
  const aborter = new AbortController();

  function buildHeaders(): Record<string, string> {
    const headers: Record<string, string> = { "content-type": "application/json" };
    if (options.persona) headers["x-snapback-persona"] = options.persona;
    if (options.token) headers["authorization"] = `Bearer ${options.token}`;
    return headers;
  }

  async function postJson(
    path: string,
    body: Record<string, unknown>,
  ): Promise<
    | { readonly ok: true; readonly response: Response; readonly json: Record<string, unknown> }
    | { readonly ok: false; readonly why: Refusal }
  > {
    if (closed) {
      return {
        ok: false,
        why: { code: "E_CLOSED", family: "client", message: "this driver is closed" },
      };
    }
    let response: Response;
    try {
      response = await doFetch(`${baseUrl}${path}`, {
        method: "POST",
        headers: buildHeaders(),
        body: JSON.stringify(body),
        signal: aborter.signal,
      });
    } catch (error) {
      if (closed) {
        return {
          ok: false,
          why: { code: "E_CLOSED", family: "client", message: "this driver is closed" },
        };
      }
      currentLink = "offline";
      return {
        ok: false,
        why: { code: "E_OFFLINE", family: "link", message: transportFailureMessage(error) },
      };
    }

    if (closed) {
      return {
        ok: false,
        why: { code: "E_CLOSED", family: "client", message: "this driver is closed" },
      };
    }

    currentLink = response.status === 401 ? "signed-out" : "online";

    let parsed: unknown;
    try {
      parsed = await response.json();
    } catch {
      return {
        ok: false,
        why: {
          code: "E_HTTP_RESPONSE",
          family: "link",
          message: `HTTP ${response.status}: response body is not valid JSON`,
        },
      };
    }

    const json = asRecord(parsed);
    if (!json) {
      return {
        ok: false,
        why: {
          code: "E_HTTP_RESPONSE",
          family: "link",
          message: `HTTP ${response.status}: response body must be a JSON object`,
        },
      };
    }

    return { ok: true, response, json };
  }

  async function dispatchSource<T = unknown>(
    source: string,
    args: Record<string, unknown> = {},
  ): Promise<ExactReadState<T>> {
    const reply = await postJson(`/q/${encodeURIComponent(source)}`, { args });
    if (!reply.ok) return normalizeRead<T>({ denied: reply.why });

    const { response, json } = reply;
    const refusal = extractRefusal(json.denied ?? json.why);
    if (refusal) {
      if (refusal.code === "E_AUTH" && response.status === 401) currentLink = "signed-out";
      return normalizeRead<T>({ denied: refusal });
    }
    if (!response.ok) {
      return normalizeRead<T>({
        denied: {
          code: "E_HTTP_RESPONSE",
          family: "link",
          message: `HTTP ${response.status} without a Snapback refusal`,
        },
      });
    }
    if (json.loading === true || !("data" in json)) {
      return normalizeRead<T>({ loading: true });
    }
    return normalizeRead<T>(classifyReadyRead<T>(json));
  }

  async function dispatchMutation<R = unknown>(
    mutation: string,
    args: Record<string, unknown> = {},
    mutationOptions?: ExactMutationOptions,
  ): Promise<ExactWriteState<R>> {
    const writeId = mutationOptions?.id ?? mintWriteId();
    const reply = await postJson(`/m/${encodeURIComponent(mutation)}`, { id: writeId, args });
    if (!reply.ok) {
      return normalizeWrite<R>({ state: "failed", id: writeId, why: reply.why });
    }

    const { response, json } = reply;
    const responseId = typeof json.id === "string" && json.id.length > 0 ? json.id : writeId;
    const refusal = extractRefusal(json.why ?? json.denied);
    if (refusal || json.state === "failed") {
      if (refusal?.code === "E_AUTH" && response.status === 401) currentLink = "signed-out";
      return normalizeWrite<R>({
        state: "failed",
        id: responseId,
        why: refusal ?? {
          code: "E_HTTP_RESPONSE",
          family: "link",
          message: `HTTP ${response.status}: mutation failed without a Snapback refusal`,
        },
      });
    }
    if (!response.ok) {
      return normalizeWrite<R>({
        state: "failed",
        id: responseId,
        why: {
          code: "E_HTTP_RESPONSE",
          family: "link",
          message: `HTTP ${response.status} without a Snapback refusal`,
        },
      });
    }
    if (json.state === "pending") {
      return normalizeWrite<R>({ state: "pending", id: responseId });
    }
    if (json.state === "sent") {
      const seq = typeof json.seq === "number" && Number.isFinite(json.seq) ? json.seq : 0;
      if (json.replayed === true) {
        return normalizeWrite<R>({ state: "sent", id: responseId, seq, replayed: true });
      }
      return normalizeWrite<R>({
        state: "sent",
        id: responseId,
        seq,
        result: json.result as R,
      });
    }
    return normalizeWrite<R>({
      state: "failed",
      id: responseId,
      why: {
        code: "E_HTTP_RESPONSE",
        family: "link",
        message: `HTTP ${response.status}: unrecognized mutation state`,
      },
    });
  }

  return {
    wasmAssetUrl,
    opener,
    api: options.api,
    dispatchSource,
    dispatchMutation,
    normalizeRead,
    normalizeWrite,
    link: () => currentLink,
    async close() {
      if (closed) return;
      closed = true;
      aborter.abort();
    },
  };
}

export const createExactDriver = createExactSnapback;
