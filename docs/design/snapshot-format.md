# Snapshot format

How [snapshots](snapshots.md) are written and read.

## Publication

A save writes a new directory, `g-<time>-<pid>-<counter>`, syncs each file, checks the SHA-256 checksums, then replaces `CURRENT` atomically with a synced temporary file. A reader opens `CURRENT` once and keeps the files of that generation, so a later save never mixes its records and vectors.

- **One writer.** Each save takes a non-blocking lock on `WRITER.lock`. A second writer gets `state.snapshot_locked`.
- **Failures.** An error before publication leaves the previous generation current. After publication, the new one may be current: load to find out.
- **Durability.** On Unix, the generation, root and parent directories are synced too. Windows has no directory sync in Rust's standard library, so a power loss there may lose the last publication. Process kills are tested; power loss is not.
- **Local filesystems only.** Network shares, and changes made to a live generation by other programs, are not supported.

## Loading

Every byte decoded is covered by a checksum. Headers, sizes, counts, field states, values, vector offsets, finiteness and unit norms are checked before use, and sizes are checked against the remaining bytes before any allocation. Exact, lexical and partition indexes are rebuilt; vectors are installed as saved, without inference. The embedding cache starts empty.

An approximate index is not saved: the manifest records its settings in `ann`, and the graph is rebuilt from the vectors. Its results may differ from before the save; exhaustive results do not.

## Layout, format 1

Binary values are little-endian. Counts and string lengths are u64, strings are UTF-8, IDs and integers i64, exact floats f64 and vectors f32. Nothing platform-specific, no pickle and no third-party internal layout is stored.

| File | Content |
| --- | --- |
| `CURRENT` | Generation name and manifest SHA-256, one per line; at most 256 bytes |
| `manifest.json` | Format, normalizer, scoring and search versions; schema and its fingerprint; Finder configuration; model identity; record count, dimension, and size and SHA-256 of both data files; learned weights, if any. At most 1 MiB |
| `COMPLETE` | SHA-256 of the manifest, in hexadecimal |
| `records.bin` | `UNIVOR01`, record count, records in slot order |
| `vectors.bin` | `UNIVOV01`, field count, then for each semantic field: dimension, unique rows, records, a u32 row per record (`0xffffffff` when absent), and the rows |

**Records.** An ID tag (0 none, 1 integer, 2 string), the partition values, then each compared field: a state (0 absent, 1 null, 2 normalized text, 3 typed value), a mask of the normalizations applied (Unicode form, case, trailing dot, key order) and three explanation fingerprints. Typed values are tagged 0 null, 1 bool, 2 i64, 3 f64, 4 string, 5 list, 6 map; map keys are NFC and sorted. Trigrams and the int8 copies of the vectors are not stored: loading recomputes them.

**Manifest.** Field paths are arrays of keys. The Finder configuration keeps the Python schema, the model reference as given and as resolved, the capacity and the budgets. Changing the meaning of any of these needs a new format version; the schema fingerprint is an extra check, not the only one.

**Weights.** After a `fit`, the manifest has one more key, `weights`:

| Key | Content |
| --- | --- |
| `version`, `scoring`, `schema_fingerprint`, `model` | What the weights were learned under: `WEIGHTS_VERSION`, `SCORING_VERSION`, the schema and the model identity. Each must be that of the index restored |
| `generation`, `records` | The generation the fit read and its active records |
| `rows`, `rounds`, `share` | Candidate pairs learned from, rounds of expectation maximisation, and the share of those pairs in the agreeing class |
| `prior`, `fields` | The prior, then for each field in schema order `m`, `u` and `bits` at the levels equal, close, partial and different |

- **Numbers are decimal strings**, the shortest that read back as the same f64. The JSON reader may return a neighbour of a number written as a JSON number, and a pair would no longer weigh the same after a load.
- **Checked before use:** the four conditions above, the number of fields, probabilities in `[0, 1]` and finite bits. Anything else is `state.snapshot_invalid`. The weights version is checked when the snapshot is opened, before a model is resolved.
- **The format stays at 1.** Without weights, the key is absent and the manifest is the one written before it existed: earlier snapshots load as never fitted, and earlier releases load a snapshot without weights. The manifest refuses unknown keys, so an earlier release refuses a snapshot with weights instead of dropping them. A new format version would have refused every existing snapshot for a key they do not need.
