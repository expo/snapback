# Companion metadata at admission

`E_ADMISSION_KEYS` means the list is invalid or the write cannot carry it.
Use at most 16 pairs, with up to 256 UTF-8 bytes per key and 64 KiB total in
values. Choose app keys other than `write-history` and `server-clock-floor`.
The SDK also reserves `server-clock`, `delivery-active`, `syncedAt:wall:1`,
`media:manifest`, and keys starting with `media:bytes:`.
Use an ordinary mutation on a current local device. The online-only tier and
upload admission refuse companion keys. Rebuild an older local runtime before
retrying.

Pass `{ waitSeconds: 0, companionKeys: [["composer:draft", null]] }` to
`client.mutate(op, args, options)` to delete a draft when the local device takes
custody. A text value sets the key. Read it through the device's metadata read.
The edits stay in the admitting store and commit with the outbox. Repeating an
id still in the outbox preserves the first admission's edits. In the web journal,
the 64 KiB limit on each intent covers its original record. The 256 KiB total
journal limit includes the serialized companion values.
