# Snapshots

```python
from univo import Finder

finder = Finder(offline=True)
finder.add(["Northwind Traders", "NORTHWIND TRADERS", "Contoso"])
finder.save("./company-index")

restored = Finder.load("./company-index", offline=True)
assert restored.stats()["records"] == 3
```

A `Finder` lives in memory. `save` writes all its records to disk at once, and changes made afterwards are lost unless you save again. There is no write-ahead log.

## What is saved

A snapshot holds the IDs, partition keys, compared fields in normalized form, vectors, and the [learned weights](#learned-weights) of an index that was fitted. Fields outside the schema and the original spelling are not kept; scores and explanations come out the same after loading.

A snapshot is protected against corruption by checksums, but it is neither encrypted nor authenticated. On Unix, its files are readable only by their owner. Keep it as you would keep the data.

## Loading

`Finder.load` checks the files and restores the index without encoding anything again. A semantic snapshot loads the model it was built with, at the same revision, even if the default model has changed since. With `offline=True`, that model must already be in the cache.

A snapshot from a release with a different format, normalizer, scoring or search version is refused with `IndexCompatibilityError`. Rebuild it from the original records ([stability](../reference/api.md#stability)).

## Learned weights

After [`fit`](../reference/api.md#fit), `save` writes the weights with the records, and a loaded index gives each pair the probability it had before the save.

```python
from univo import Finder, Schema, Text

schema = Schema(id_field="id", fields={"name": Text(), "city": Text()})
finder = Finder(schema=schema, offline=True)
finder.add([{"id": 1, "name": "Ada Lovelace", "city": "London"}, {"id": 2, "name": "Alan Turing", "city": "London"}])
finder.fit()
finder.save("./people-index")

restored = Finder.load("./people-index", offline=True)
assert restored.stats()["fitted_records"] == 2
```

- **With them:** how many records the fit saw and the generation it read. `stats()` returns both after loading, so the age of the weights is not lost.
- **Not with them:** how common each value is. It is counted again from the records restored, as after any change.
- **Never fitted, or saved before weights were kept:** the snapshot loads, `stats()["fitted"]` is 0, and `min_probability` raises `state.not_fitted` until a `fit`. Nothing is learned while loading.
- **Learned under another weights version, scoring version, schema or model:** the whole snapshot is refused with `state.snapshot_invalid`, as for the other versions. Weights dropped in silence would turn an index that decides by probability into one that cannot.
- **A release that does not know weights** refuses a snapshot that holds some, and still loads one that does not.

## Limits

| Option | Default | |
| --- | --- | --- |
| `save(path, max_snapshot_bytes=...)` | 512 MiB | Size of the files written |
| `load(path, max_snapshot_bytes=...)` | 512 MiB | Size of the files read |
| `load(path, max_records=...)` | 100,000 | Records restored; raise it for larger indexes |

## Concurrent use and disk space

One process saves at a time; a second one gets `state.snapshot_locked`. Readers always see a complete snapshot, even while a save is running.

Each save adds a new generation and keeps the old ones, so that open readers stay valid. Nothing is deleted automatically, so old generations still hold records removed since. To reclaim space, remove old `g-*` directories when no process uses the snapshot, keeping `CURRENT` and the generation it names.

Snapshots are meant for local disks, not network shares. How files are published and laid out: [snapshot format](snapshot-format.md).
