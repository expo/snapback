import type { MutateOptions, Refusal } from "./contract.ts";

type CompanionKeys = NonNullable<MutateOptions["companionKeys"]>;
const unpairedSurrogate = /[\uD800-\uDFFF]/u;
// Match the dispatcher before the web journal can capture a write.
const reserved = ["write-history", "server-clock-floor", "server-clock", "delivery-active", "syncedAt:wall:1", "media:manifest"];

export const companionKeyRefusal = (message: string): Refusal => ({ code: "E_ADMISSION_KEYS", family: "schema", message });
export const uploadCompanionKeyRefusal = () => companionKeyRefusal("admit_upload does not accept companion keys");
export const companionKeysNeedDevice = () => companionKeyRefusal("companion keys require an ordinary mutation admitted by a local device");
export const hasCompanionKeys = (value: unknown): boolean => value !== undefined && (!Array.isArray(value) || value.length > 0);

// With no entry this request can never admit. A current dispatcher validates
// the field first. An older one skips it and rejects the absent entry instead.
export const companionKeysProbe = Object.freeze({ op: "admit", companion_keys: null });
export function companionKeysSupportRefusal(reply: Record<string, unknown>): Refusal | undefined {
  if ((reply.denied as Refusal | undefined)?.code !== "E_ADMISSION_KEYS") {
    return companionKeyRefusal("this device runtime does not support companion keys; rebuild the local device before retrying");
  }
}

// The dispatcher validates the same bounds. The web host must also refuse
// invalid keys before its synchronous journal makes the write recoverable.
export function snapshotCompanionKeys(value: unknown): { keys?: CompanionKeys; denied?: Refusal } {
  if (value === undefined) return {};
  if (!Array.isArray(value) || value.length > 16) return { denied: companionKeyRefusal("companion keys must be a list of at most 16 pairs") };
  if (value.length === 0) return {};
  const utf8 = new TextEncoder();
  const keys: [string, string | null][] = [];
  let valueBytes = 0;
  for (const pair of value) {
    if (!Array.isArray(pair) || pair.length !== 2) return { denied: companionKeyRefusal("each companion key must be a [text, text or null] pair") };
    const [key, text] = pair;
    if (typeof key !== "string" || unpairedSurrogate.test(key) || (text !== null && (typeof text !== "string" || unpairedSurrogate.test(text)))) {
      return { denied: companionKeyRefusal("each companion key must be a [text, text or null] pair") };
    }
    if (key.length > 256 || utf8.encode(key).length > 256) return { denied: companionKeyRefusal("a companion key exceeds 256 UTF-8 bytes") };
    if (reserved.includes(key) || key.startsWith("media:bytes:")) return { denied: companionKeyRefusal(`companion key ${key} is reserved`) };
    if (text !== null) {
      if (text.length > 64 * 1024 - valueBytes) return { denied: companionKeyRefusal("companion values exceed 64 KiB in total") };
      valueBytes += utf8.encode(text).length;
      if (valueBytes > 64 * 1024) return { denied: companionKeyRefusal("companion values exceed 64 KiB in total") };
    }
    keys.push([key, text]);
  }
  return { keys };
}
