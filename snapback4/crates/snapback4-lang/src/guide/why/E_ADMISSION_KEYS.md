# Companion metadata at admission

`E_ADMISSION_KEYS` means the list is invalid or the write cannot carry it.
Use at most 16 pairs, with up to 256 UTF-8 bytes per key and 64 KiB total in
values. Choose app keys other than `write-history` and `server-clock-floor`.
The SDK also reserves `server-clock`, `delivery-active`, `syncedAt:wall:1`,
`media:manifest`, and keys starting with `media:bytes:`.
Use an ordinary mutation on a current local device. `client.mutate` refuses
companion keys for ephemeral operations and in the online-only tier. Upload
admission also refuses them. Rebuild an older local runtime before retrying.

Pass `{ waitSeconds: 0, companionKeys: [["composer:draft", null]] }` to
`client.mutate(op, args, options)` to delete a draft when the local device takes
custody. A text value sets the key. Read it through the device's metadata read.
Repeating an id that is still queued returns the first admission and applies
no edits, whether the keys match or differ. Use a new id for a changed draft.
Once the entry has left the outbox and the client no longer holds its receipt,
admitting the id again is a new admission and applies the keys it carries.

In the web journal, the 64 KiB per-intent limit excludes the companion payload.
The 256 KiB journal total includes it. See the `MutateOptions.companionKeys`
API comment for server refusals and `CLIENT-AND-OPERATIONS.md` under Intent
cards through settlement for tab adoption.
