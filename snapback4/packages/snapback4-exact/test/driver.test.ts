import { describe, expect, test } from "bun:test";
import { existsSync, readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import type { Read, Write } from "snapback4/contract";
import { memoryPersistence } from "snapback4/web";
import {
  DEFAULT_WASM_ASSET_URL,
  DEFAULT_WASM_GLUE_ASSET_URL,
  PACKAGE_NAME,
  WASM_ASSET_PATH,
  WASM_GLUE_ASSET_PATH,
  createExactDriver,
  createExactSnapback,
  normalizeRead,
  normalizeWrite,
  publishedAssetUrl,
} from "../src/index.ts";

const pkgRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");

function validateExactWebAssets(manifest: unknown, expectedPackage: string): string[] {
  expect(manifest).toBeObject();
  const obj = manifest as Record<string, unknown>;
  expect(obj.name).toBe(expectedPackage);
  expect(obj.web).toBeObject();
  const web = obj.web as Record<string, unknown>;
  expect(Array.isArray(web.assets)).toBe(true);
  const assets = web.assets as unknown[];
  expect(assets.length).toBeGreaterThan(0);

  const seen = new Set<string>();
  const published: string[] = [];
  for (const entry of assets) {
    expect(typeof entry).toBe("string");
    const rel = entry as string;
    // Matches exact3 web/src/assets.rs validate_relative_asset + duplicate rules.
    expect(rel.length).toBeGreaterThan(0);
    expect(rel.startsWith("/")).toBe(false);
    expect(rel.includes("\\")).toBe(false);
    expect(rel.includes("\0")).toBe(false);
    for (const seg of rel.split("/")) {
      expect(seg.length).toBeGreaterThan(0);
      expect(seg).not.toBe(".");
      expect(seg).not.toBe("..");
    }
    const publishedPath = `assets/${expectedPackage}/${rel}`;
    expect(seen.has(publishedPath)).toBe(false);
    seen.add(publishedPath);
    published.push(`/${publishedPath}`);
  }
  return published;
}

describe("exact.json web.assets manifest", () => {
  test("matches Exact3 web/src/assets.rs schema and default URLs", () => {
    const pkg = JSON.parse(readFileSync(resolve(pkgRoot, "package.json"), "utf8")) as {
      name: string;
      exports: Record<string, unknown>;
    };
    const exactJson = JSON.parse(readFileSync(resolve(pkgRoot, "exact.json"), "utf8")) as unknown;

    expect(pkg.name).toBe(PACKAGE_NAME);
    expect(pkg.exports["./exact.json"]).toBe("./exact.json");

    const publishedUrls = validateExactWebAssets(exactJson, pkg.name);
    expect(publishedUrls).toEqual([
      publishedAssetUrl(WASM_GLUE_ASSET_PATH),
      publishedAssetUrl(WASM_ASSET_PATH),
    ]);
    expect(DEFAULT_WASM_GLUE_ASSET_URL).toBe("/assets/snapback4-exact/assets/snapback4_device.js");
    expect(DEFAULT_WASM_ASSET_URL).toBe("/assets/snapback4-exact/assets/snapback4_device_bg.wasm");
  });

  test("matches Exact3 contract/cli/src/native/slot.rs native manifest schema", () => {
    const exactJson = JSON.parse(readFileSync(resolve(pkgRoot, "exact.json"), "utf8")) as {
      native?: {
        rust?: unknown;
        class?: unknown;
        link?: unknown;
        prewarmSafe?: unknown;
        library?: unknown;
      };
    };

    expect(exactJson.native).toBeObject();
    const native = exactJson.native!;
    expect(typeof native.rust).toBe("string");
    expect(existsSync(resolve(pkgRoot, native.rust as string))).toBe(true);

    expect(typeof native.class).toBe("string");
    expect(native.class as string).toMatch(/^[A-Za-z_][A-Za-z0-9_]*(::[A-Za-z_][A-Za-z0-9_]*)*$/);

    expect(typeof native.link).toBe("string");
    expect(native.link as string).toMatch(/^[A-Za-z_][A-Za-z0-9_-]*$/);

    expect(typeof native.prewarmSafe).toBe("boolean");
    expect(native.prewarmSafe).toBe(false);

    expect(native.library).toBeObject();
    expect(Array.isArray(native.library)).toBe(false);
    for (const [triple, entry] of Object.entries(native.library as Record<string, unknown>)) {
      expect(triple).toMatch(/^[A-Za-z0-9_-]+$/);
      expect(entry).toBeObject();
      const artifact = entry as Record<string, unknown>;
      expect(typeof artifact.url).toBe("string");
      expect((artifact.url as string).length).toBeGreaterThan(0);
      expect(artifact.url as string).not.toMatch(/[\s\x00-\x1f]/);
      expect(typeof artifact.sha256).toBe("string");
      expect(artifact.sha256 as string).toMatch(/^[0-9a-f]{64}$/);
    }
  });
});

describe("normalizeRead", () => {
  test("covers all five Read<T> states", () => {
    const loading: Read<string[]> = { loading: true };
    expect(normalizeRead(loading)).toEqual({
      status: "loading",
      complete: false,
      fresh: false,
    });

    const present: Read<{ id: string }[]> = {
      existence: "present",
      data: [{ id: "1" }],
      complete: true,
      cut: null,
      fresh: true,
    };
    expect(normalizeRead(present)).toEqual({
      status: "present",
      data: [{ id: "1" }],
      complete: true,
      fresh: true,
    });

    const partial: Read<{ id: string }[]> = {
      existence: "partial",
      data: [],
      complete: false,
      cut: "meter",
      fresh: false,
    };
    expect(normalizeRead(partial)).toEqual({
      status: "partial",
      data: [],
      complete: false,
      fresh: false,
    });

    const absentList: Read<{ id: string }[]> = {
      existence: "absent",
      data: [],
      complete: true,
      cut: null,
      fresh: true,
    };
    expect(normalizeRead(absentList)).toEqual({
      status: "absent",
      data: [],
      complete: true,
      fresh: true,
    });

    const absentPoint: Read<{ id: string } | null> = {
      existence: "absent",
      data: null,
      complete: true,
      cut: null,
      fresh: false,
    };
    expect(normalizeRead(absentPoint)).toEqual({
      status: "absent",
      data: null,
      complete: true,
      fresh: false,
    });

    const denied: Read<string[]> = {
      denied: { code: "E_AUTH", family: "auth", message: "sign in to continue" },
    };
    expect(normalizeRead(denied)).toEqual({
      status: "denied",
      complete: false,
      fresh: false,
      deniedCode: "E_AUTH",
      deniedMessage: "sign in to continue",
    });
  });
});

describe("normalizeWrite", () => {
  test("covers pending, sent (fresh + replayed), and failed Write<R> states", () => {
    const pending: Write<{ id: string }> = { state: "pending", id: "01J00000000000000000000001" };
    expect(normalizeWrite(pending)).toEqual({
      status: "pending",
      id: "01J00000000000000000000001",
    });

    const sent: Write<{ id: string }> = {
      state: "sent",
      id: "01J00000000000000000000002",
      seq: 7,
      result: { id: "row-1" },
    };
    expect(normalizeWrite(sent)).toEqual({
      status: "sent",
      id: "01J00000000000000000000002",
      seq: 7,
      result: { id: "row-1" },
    });

    const replayed: Write<{ id: string }> = {
      state: "sent",
      id: "01J00000000000000000000003",
      seq: 7,
      replayed: true,
    };
    expect(normalizeWrite(replayed)).toEqual({
      status: "sent",
      id: "01J00000000000000000000003",
      seq: 7,
    });

    const failed: Write<{ id: string }> = {
      state: "failed",
      id: "01J00000000000000000000004",
      why: { code: "NOT_MEMBER", family: "rule", message: "join the room before posting" },
    };
    expect(normalizeWrite(failed)).toEqual({
      status: "failed",
      id: "01J00000000000000000000004",
      deniedCode: "NOT_MEMBER",
      deniedMessage: "join the room before posting",
    });
  });
});

describe("createExactSnapback", () => {
  test("uses default Exact3 wasm asset URL and respects wasmUrl override", () => {
    const defaultDriver = createExactSnapback({
      url: "http://127.0.0.1:4400/",
      api: {},
      persist: memoryPersistence(),
    });
    expect(defaultDriver.wasmAssetUrl).toBe(DEFAULT_WASM_ASSET_URL);
    expect(typeof defaultDriver.opener.open).toBe("function");
    expect(defaultDriver.link()).toBe("online");

    const customDriver = createExactSnapback({
      url: "http://127.0.0.1:4400",
      api: {},
      wasmUrl: "https://cdn.example.com/custom/snapback4_device_bg.wasm",
      persist: memoryPersistence(),
    });
    expect(customDriver.wasmAssetUrl).toBe("https://cdn.example.com/custom/snapback4_device_bg.wasm");
  });

  test("dispatches POST /q/<op> and POST /m/<op> with x-snapback-persona and normalizes success + refusals", async () => {
    const calls: Array<{ url: string; method: string; headers: Record<string, string>; body: unknown }> = [];

    const stubFetch: typeof fetch = (async (input, init) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      const method = init?.method ?? "GET";
      const headers = (init?.headers ?? {}) as Record<string, string>;
      const body = typeof init?.body === "string" ? JSON.parse(init.body) : undefined;
      calls.push({ url, method, headers, body });

      if (url.endsWith("/q/notes_list")) {
        return new Response(
          JSON.stringify({ data: [{ id: "n1", title: "Buy milk" }], complete: true, seq: 3 }),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      }
      if (url.endsWith("/q/empty_list")) {
        return new Response(
          JSON.stringify({ data: [], complete: true, seq: 3, next: null }),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      }
      if (url.endsWith("/q/secret_room")) {
        return new Response(
          JSON.stringify({
            denied: { code: "E_AUTH", family: "auth", message: "session revoked" },
          }),
          { status: 401, headers: { "content-type": "application/json" } },
        );
      }
      if (url.endsWith("/m/notes_create")) {
        return new Response(
          JSON.stringify({
            state: "sent",
            id: body.id,
            seq: 4,
            result: { id: "n2", title: body.args.title },
            replayed: false,
          }),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      }
      if (url.endsWith("/m/post_message")) {
        return new Response(
          JSON.stringify({
            state: "failed",
            id: body.id,
            why: { code: "NOT_MEMBER", family: "rule", message: "viewer is not a member of this room" },
          }),
          { status: 403, headers: { "content-type": "application/json" } },
        );
      }
      return new Response(JSON.stringify({ denied: { code: "E_ROUTE", family: "route", message: "unknown" } }), {
        status: 404,
        headers: { "content-type": "application/json" },
      });
    }) as typeof fetch;

    const driver = createExactSnapback({
      url: "http://127.0.0.1:4400/",
      api: { notes_list: { kind: "query" }, notes_create: { kind: "mutation" } },
      persona: "alice",
      persist: memoryPersistence(),
      fetch: stubFetch,
    });

    const listRead = await driver.dispatchSource<{ id: string; title: string }[]>("notes_list", { limit: 10 });
    expect(listRead).toEqual({
      status: "present",
      data: [{ id: "n1", title: "Buy milk" }],
      complete: true,
      fresh: true,
    });

    const absentRead = await driver.dispatchSource<unknown[]>("empty_list");
    expect(absentRead).toEqual({
      status: "absent",
      data: [],
      complete: true,
      fresh: true,
    });

    const created = await driver.dispatchMutation<{ id: string; title: string }>(
      "notes_create",
      { title: "Walk dog" },
      { id: "01J00000000000000000000010" },
    );
    expect(created).toEqual({
      status: "sent",
      id: "01J00000000000000000000010",
      seq: 4,
      result: { id: "n2", title: "Walk dog" },
    });

    const notMember = await driver.dispatchMutation(
      "post_message",
      { room: "r1", body: "hello" },
      { id: "01J00000000000000000000011" },
    );
    expect(notMember).toEqual({
      status: "failed",
      id: "01J00000000000000000000011",
      deniedCode: "NOT_MEMBER",
      deniedMessage: "viewer is not a member of this room",
    });
    expect(driver.link()).toBe("online");

    const authDenied = await driver.dispatchSource("secret_room");
    expect(authDenied).toEqual({
      status: "denied",
      complete: false,
      fresh: false,
      deniedCode: "E_AUTH",
      deniedMessage: "session revoked",
    });
    expect(driver.link()).toBe("signed-out");

    // Verify wire paths, HTTP methods, persona header, and bodies.
    expect(calls[0]).toEqual({
      url: "http://127.0.0.1:4400/q/notes_list",
      method: "POST",
      headers: {
        "content-type": "application/json",
        "x-snapback-persona": "alice",
      },
      body: { args: { limit: 10 } },
    });
    expect(calls[2]).toEqual({
      url: "http://127.0.0.1:4400/m/notes_create",
      method: "POST",
      headers: {
        "content-type": "application/json",
        "x-snapback-persona": "alice",
      },
      body: { id: "01J00000000000000000000010", args: { title: "Walk dog" } },
    });

    await driver.close();
    const afterClose = await driver.dispatchSource("notes_list");
    expect(afterClose.status).toBe("denied");
    expect(afterClose.deniedCode).toBe("E_CLOSED");
  });

  test("handles partial reads, auto-minted mutation ids, replayed receipts, and offline failures", async () => {
    expect(createExactDriver).toBe(createExactSnapback);
    let mintedId = "";

    const stubFetch: typeof fetch = (async (input, init) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      const body = typeof init?.body === "string" ? JSON.parse(init.body) : undefined;
      if (url.endsWith("/q/cut_list")) {
        return new Response(
          JSON.stringify({ data: [], complete: false, cut: "meter", fresh: false }),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      }
      if (url.endsWith("/m/auto_id")) {
        mintedId = body.id;
        return new Response(
          JSON.stringify({ state: "sent", id: body.id, seq: 9, replayed: true }),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      }
      throw new Error("ECONNREFUSED");
    }) as typeof fetch;

    const driver = createExactDriver({
      url: "http://127.0.0.1:4400",
      api: {},
      persist: memoryPersistence(),
      fetch: stubFetch,
    });

    const partialRead = await driver.dispatchSource<unknown[]>("cut_list");
    expect(partialRead).toEqual({
      status: "partial",
      data: [],
      complete: false,
      fresh: false,
    });

    const replayed = await driver.dispatchMutation("auto_id", { value: 1 });
    expect(mintedId).toMatch(/^[0-7][0-9A-HJKMNP-TV-Z]{25}$/);
    expect(replayed).toEqual({
      status: "sent",
      id: mintedId,
      seq: 9,
    });
    expect("result" in replayed).toBe(false);

    const offlineRead = await driver.dispatchSource("unreachable");
    expect(offlineRead).toEqual({
      status: "denied",
      complete: false,
      fresh: false,
      deniedCode: "E_OFFLINE",
      deniedMessage: "ECONNREFUSED",
    });
    expect(driver.link()).toBe("offline");
  });
});
