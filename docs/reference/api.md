# Python API

Everything `import univo` exposes. Names not listed here, and names starting with `_`, are private and may change ([stability](api.md#stability)).

```python
from univo import Finder, Schema, Text, Exact                 # build and search
from univo import Match, Report, Weights                      # pairs
from univo import Group, Groups, MergedRecord, Decision       # groups, checks
from univo import UnivoError                                  # and one subclass per kind of error
import univo.models                                           # models: download, inspect
```

Record IDs (`RecordId`) are `str` or `int`. Without an `id_field`, records get their position in the input as ID.

## Finder

```python
Finder(*, fields=None, id_field=None, schema=None, model=None, model_path=None,
       hub_url=None, offline=False, cache_dir=None, threads=None, max_records=100_000,
       max_exhaustive_pairs=1_000_000, max_semantic_comparisons=1_000_000,
       embedding_cache_bytes=4 << 20, retrieval="exact", ann_ef_search=512,
       ann_max_candidates=1024)
```

Finds duplicates in a batch (`find`, `group`) or between two (`link`), and keeps an index of records to search and update (`add`, `upsert`, `remove`, `search`, `check_or_add`). Creating a Finder loads no model and opens no connection. A Finder is safe to share between threads: searches run in parallel, changes one at a time.

| Parameter | Default | Meaning |
| --- | --- | --- |
| `fields` | `None` | Field paths, each compared as `Text()`. A shortcut for a `schema`. Without `fields` or `schema`, each record is one string compared as `Text()`. |
| `id_field` | `None` | With `fields`: the field holding each record's ID. |
| `schema` | `None` | A [`Schema`](#schema). Exclusive of `fields` and `id_field`. |
| `model` | `None` | Embedding model for semantic fields: `"default"`, a Hugging Face repository `"org/name"` or `"org/name@revision"`, or a local path ([models](../design/models.md)). `None` is the default model. |
| `model_path` | `None` | A local model directory. Exclusive of `model`. |
| `hub_url` | `None` | A Hugging Face compatible mirror. Defaults to `HF_ENDPOINT`, then `https://huggingface.co`. |
| `offline` | `False` | Never connect: use only the cache or a local model. |
| `cache_dir` | `None` | Model cache. Defaults to `UNIVO_CACHE_DIR`, then the platform cache directory. |
| `threads` | `None` | Threads for `find`, `link`, `group` and encoding. `None` uses every core. |
| `max_records` | `100_000` | Records an index may hold, from 1 to 2³² − 1. Above it: `ResourceLimitError`. |
| `max_exhaustive_pairs` | `1_000_000` | Pairs a `find`, `link` or `group` with `exhaustive=True` may compare. |
| `max_semantic_comparisons` | `1_000_000` | Vector comparisons a `find`, `link` or `group` with semantic fields may make, with either `retrieval`, unless `exhaustive=True`. It is checked before the work, as a conservative bound: about n² for n records in one partition with `"exact"`, or n × m to link n records with m, so the default covers about 1,000 records per partition. Above it: `ResourceLimitError`; raise it for larger batches. |
| `embedding_cache_bytes` | `4 << 20` | Memory for recently encoded texts, so repeated texts are encoded once. `0` disables it ([embedding cache](../design/embedding-cache.md)). |
| `retrieval` | `"exact"` | `"exact"` compares every vector of a partition; `"hnsw"` uses an approximate graph ([approximate search](../design/approximate-search.md)). |
| `ann_ef_search` | `512` | With `"hnsw"`: breadth of the graph search, from 1 to 8,192. Higher finds more, slower. |
| `ann_max_candidates` | `1024` | With `"hnsw"`: candidates read per field, from 1 to 100,000. |

### find

```python
finder.find(records, *, min_score=0.8, limit=1000, max_entries=None, exhaustive=False,
            min_probability=None, labels=()) -> Report
```

Every pair of `records` scoring at least `min_score`, best first. The records are indexed temporarily; the Finder's own index is unchanged.

With `min_probability`, pairs are decided by weights learned from `records` themselves, without labels, instead of the score ([learned weights](scoring.md#learned-weights)): every pair that is one entity with at least that probability, most certain first.

| Parameter | Default | Meaning |
| --- | --- | --- |
| `records` | | An iterable of records: strings, or dicts matching the schema. Or a [table](#tables). |
| `min_score` | `0.8` | Lowest score returned, in `(0, 1]`. |
| `limit` | `1000` | Matches returned. `total_matches` counts all of them. |
| `max_entries` | `None` | Index entries one candidate lane may read per record. Reaching it sets `candidate_truncated`. `None` is unlimited. With `min_probability`, any value makes each record search on its own, which is slower, and changes what `candidates` counts. |
| `exhaustive` | `False` | Compare every pair, without candidate search, within `max_exhaustive_pairs`. The reference for any other mode. |
| `min_probability` | `None` | A number in `(0, 1]`: decide by learned weights. `min_score` is then not used, each match has a `probability`, and the report has the `weights`. It needs records with several fields and enough duplicates to learn from, a few hundred records at least: with fewer than 200 candidate pairs the report warns that probabilities are unreliable. New after 1.0.2. |
| `labels` | `()` | With `min_probability`: an iterable of `(left_id, right_id, same)`, pairs you know to be one entity (`True`) or not (`False`), which correct the learned weights ([labels](../design/labels.md)). Without `id_field`, IDs are positions, which change with the table. A pair stays decided by the weights, whatever its label. Labels that cannot be used are counted in a warning, and labels that may mislead give one; contradicting ones raise `InvalidParameterError`. New after 1.0.2. |

Raises `InvalidRecordError`, `DuplicateIdError` or `ResourceLimitError` before any result.

#### Tables

`find`, `link`, `group`, `add` and `upsert` take any object with an `__arrow_c_stream__` method: DataFrames of pandas and Polars, tables and record batch readers of PyArrow, DuckDB relations. The result is that of the same rows given as dicts, except that a pandas NaN is a missing value.

- **Types read**: null, boolean, integers, 32 and 64-bit floats, text, lists, structs (nested fields) and dictionaries (categories). Another type in a selected column raises `InvalidRecordError` at its first value that is not null: dates, times, decimals and binary, as their Python values would, but also fixed-size lists, list views and 16-bit floats, whose Python values are accepted. In another column it is ignored.
- **Columns**: a table without a column the schema reads raises `InvalidParameterError`, since the schema does not fit it. A key absent from one dict is a missing value. Without a schema, a table raises `InvalidParameterError`: name its columns in `fields`.
- **Series**: an object that is not a table gives one record per value. If it cannot be exported, or holds dicts, it is iterated.
- **Memory**: batches are read one at a time and released. Give a reader or a relation, not a table, to keep the source out of memory. A reader is read once: a second call finds no record.
- **Errors**: when the source fails while it is read, `RuntimeError` carries its message, as Univo received it. A library that refuses to export raises its own error. Nothing is added.

### link

```python
finder.link(left, right, *, min_score=0.8, limit=1000, max_entries=None, exhaustive=False,
            min_probability=None, labels=()) -> Report
```

Every pair of a record of `left` and one of `right` scoring at least `min_score`, best first: the matches between two sources, never those inside one. The Finder's own index is unchanged. New after 1.0.2.

- **IDs.** `left_id` is an ID of `left` and `right_id` one of `right`. The same ID in both names two records, which may match. An ID repeated inside one source raises `DuplicateIdError`. Without `id_field`, each source counts its positions from 0.
- **Every match.** A record may be in several pairs: keeping the best one is up to your code ([guide](../guide.md#link-two-lists)).
- **Limits.** `max_records` bounds both sources together. With `min_probability` and `max_entries`, give the smaller source first: the entries of `left` count in what each of its records reads.
- **Probabilities.** With `min_probability`, weights are learned from pairs across the sources only.
- **Errors.** An error in a record gives its position in its source, and a note says which source it is.

`left` and `right` are each what `records` is in `find`, a table or not, and the other options are the same.

### suggest

```python
finder.suggest(records, right=None, *, limit=10, labels=()) -> Report
```

The pairs whose labels would teach the most, the most useful first: say of each whether it is one entity, add the answers to `labels`, then ask again or call `find`, `link` or `group` with them ([labels](../design/labels.md)). The Finder's own index is unchanged. New after 1.0.2.

| Parameter | Default | Meaning |
| --- | --- | --- |
| `right` | `None` | A second source: pairs are then those of `link(records, right)`. |
| `limit` | `10` | Pairs suggested. Fewer come back when there are no more candidates. |
| `labels` | `()` | The answers so far, as in `find`. Those pairs are not suggested again. |

Each match has a `probability`, by the weights learned with `labels`. The matches are questions: many are not one entity. `total_matches` counts the pairs suggested, and `candidates` those they were chosen from; a pair can count twice, once from each record.

### group

```python
finder.group(records, *, min_score=0.8, max_group_size=100, max_pairs=1_000_000,
             max_entries=None, exhaustive=False, min_probability=None, labels=()) -> Groups
```

Groups of records to review together. A record joins a group only if it reaches `min_score` with **every** member, so chains of near matches stay apart ([groups](../design/groups.md)). The Finder's own index is unchanged.

| Parameter | Default | Meaning |
| --- | --- | --- |
| `max_group_size` | `100` | Largest group. |
| `max_pairs` | `1_000_000` | Qualifying pairs held in memory. Above it: `ResourceLimitError`. |
| `min_probability` | `None` | Propose [entities](../design/groups.md#entities) instead, by weights learned from the records as in `find`. `min_score` is then not used. New after 1.0.2. |

`records`, `min_score`, `max_entries`, `exhaustive` and `labels` are as in `find`.

### merge

```python
finder.merge(records, groups, *, default="most_common", rules=None, newest_by=None)
    -> list[MergedRecord]
```

Proposes one record for each group, in the order of the groups. Neither the records nor the Finder's index change. New after 1.0.2.

| Parameter | Default | Meaning |
| --- | --- | --- |
| `records` | | The dicts that were grouped, not a table: `df.to_dicts()` or `df.to_dict("records")`. |
| `groups` | | What `group` returned, whose `groups` are read, or an iterable of `Group` or of sequences of IDs. Each record is in one group at most. |
| `default` | `"most_common"` | The rule of the fields that `rules` does not name. |
| `rules` | `None` | A dict from a field, a key of the records, to its rule. |
| `newest_by` | `None` | The field that dates the records, for `"newest"`. Texts are ordered as texts: `2024-06-01`, not `01/06/2024`. |

| Rule | Keeps |
| --- | --- |
| `"most_common"` | The value of the most members. On a tie between texts, the one most similar to all the values, by edit distance; otherwise the first. Long texts are compared by their beginnings, 32,768 characters in all for a group. |
| `"first"` | That of the first member that has one: sort the records by source to prefer one. |
| `"longest"` | The longest text or list. |
| `"min"`, `"max"` | The lowest or the highest value. |
| `"newest"` | That of the member with the highest `newest_by`, among those that have both. |
| a function | What it returns for the list of the values, in the order of the members. |

Missing values never count: `None`, blank texts, and NaN. Values are compared as they are, without normalization: `"ADA"` and `"Ada"` are two values. The ID is always that of the first member. A nested object is one value, and one that holds the ID, for an `id_field` such as `meta.id`, is kept whole from the first member: what the others hold there is not in `discarded`. The values are those of your records, not copies of them. Raises `InvalidParameterError` for an unknown rule, field or ID.

### add

```python
finder.add(records) -> list[RecordId]
```

Adds a batch to the index and returns their IDs. The batch is added entirely or not at all. Semantic fields are encoded here. Raises `DuplicateIdError` for an ID already present.

### upsert

```python
finder.upsert(records) -> list[RecordId]
```

Adds records, or replaces those whose ID is present, in one step. Needs an `id_field` ([mutations](../design/mutations.md)).

### remove

```python
finder.remove(ids) -> list[RecordId]
```

Removes the records whose IDs are in `ids`, in one step. Returns the IDs that were not in the index.

### search

```python
finder.search(record, *, limit=10, min_score=0.8, max_entries=None, exhaustive=False) -> Report
```

Indexed records similar to `record`, best first. The index is unchanged. A record with an ID already in the index is not matched with itself. Options are as in `find`.

### check_or_add

```python
finder.check_or_add(record, *, min_score=0.8, limit=10, max_entries=None, exhaustive=False) -> Decision
```

Searches for `record` and adds it only if nothing reaches `min_score`, in one step for this Finder: two threads never both add the same duplicate. It does not coordinate other processes or a database ([concurrency](../design/concurrency.md)). Options are as in `search`.

### save

```python
finder.save(path, *, max_snapshot_bytes=512 << 20) -> None
```

Writes every indexed record, its vectors and the Finder's configuration to a new generation under `path`, then publishes it atomically: a reader sees the previous generation or the new one, never a mix. Changes made afterwards are lost unless you save again.

- **Errors before publication** leave the previous generation current. Above `max_snapshot_bytes`, `ResourceLimitError` is raised without publishing the new generation.
- **Errors after publication**, such as a failed directory sync, can leave the new generation current. After an error, load the snapshot to know which generation it holds.
- **Concurrent writers** of the same path are refused ([snapshots](../design/snapshots.md)).

### load

```python
Finder.load(path, *, offline=False, cache_dir=None, hub_url=None, threads=None,
            max_snapshot_bytes=512 << 20, max_records=100_000) -> Finder
```

A Finder restored from a snapshot, with its schema and settings. Records are not encoded again. A semantic snapshot loads the exact model it was built with, verified, from the cache when `offline`. The index holds at most the smaller of the saved limit and `max_records`: raise it to load more than 100,000 records. `max_snapshot_bytes` bounds the files read. Raises `IndexCompatibilityError` for a snapshot of another format, normalizer, scoring or search version, or model.

### config

```python
finder.config() -> dict
```

The resolved settings: schema, model reference, limits, versions and `config_fingerprint`, which changes when anything affecting results changes. `resolved_model` appears once the model is loaded.

### stats

```python
finder.stats() -> dict[str, int]
```

Index counts (`records`, `retained_slots`, `tombstones`, `generation`), estimated memory (`index_bytes`, `ann_bytes`, `ann_nodes`) and embedding cache counters (`embedding_cache_hits`, `embedding_cache_misses`, `embedding_cache_evictions`, `embedding_cache_bytes`, `embedding_cache_entries`).

## Schema

```python
Schema(fields, id_field=None, partition_by=(), max_fields=64, max_depth=16,
       max_selected_bytes=1 << 20)
```

Which fields to compare and how. Field paths use dots for nested fields: `"address.city"`.

| Parameter | Default | Meaning |
| --- | --- | --- |
| `fields` | | A mapping from field path to [`Text`](#text) or [`Exact`](#exact). |
| `id_field` | `None` | The field holding each record's ID: `str` or `int`. Needed by `upsert` and `remove`. |
| `partition_by` | `()` | Field paths. Records match only when these are equal: tenant, country, customer. Each record must have them. |
| `max_fields` | `64` | Compared fields per record. |
| `max_depth` | `16` | Nesting depth, at most 128. |
| `max_selected_bytes` | `1 << 20` | Bytes of compared values per record. |

Raises `InvalidSchemaError` when inconsistent. Fields outside the schema are ignored, and records are never modified.

## suggest_schema

```python
suggest_schema(records) -> SuggestedSchema
```

Propose a [`Schema`](#schema) from what the columns of `records` hold: an iterable of dicts, or a [table](#tables). The records are read once, without a model, and nothing is stored. Records that are plain texts are refused: they need no schema. New after 1.0.2.

### SuggestedSchema

`print` shows it as code to copy and edit, with the reasons as comments ([rules](../design/suggested-schema.md)).

| Attribute | Meaning |
| --- | --- |
| `schema` | The `Schema`: `Text` and `Exact` fields with their defaults, and `id_field` when a column named as an identifier has a different value in every record. |
| `reasons` | For each field, what its column holds. |
| `left_out` | For each other column, why it is not compared. |

Raises `InvalidParameterError` when no column can be compared.

## Text

```python
Text(mode="hybrid", weight=1.0, case_fold=True, required=False)
```

A text field.

| Parameter | Default | Meaning |
| --- | --- | --- |
| `mode` | `"hybrid"` | `"lexical"` compares spelling: edit distance and trigrams. `"semantic"` compares meaning with the model. `"hybrid"` is lexical for now. `"edit"` compares by edit distance alone, whatever the length ([scoring](scoring.md#edit-mode)); new after 1.0.2. |
| `weight` | `1.0` | Weight of the field in the score. |
| `case_fold` | `True` | Ignore case. |
| `required` | `False` | A record without this field raises `InvalidRecordError`. Otherwise a missing value gives no evidence. |

Text is normalized to Unicode NFC, and case folded unless `case_fold=False`. Whitespace is compared as it is.

## Exact

```python
Exact(normalizer="identity", weight=1.0, required=False, conflict="evidence")
```

A field compared by equality: codes, numbers, emails, booleans, lists, objects.

| Parameter | Default | Meaning |
| --- | --- | --- |
| `normalizer` | `"identity"` | `"hostname"` also lowercases ASCII letters and drops one trailing dot. |
| `weight` | `1.0` | Weight of the field in the score. |
| `required` | `False` | As in `Text`. |
| `conflict` | `"evidence"` | `"reject"` makes a difference a veto: the two records never match, whatever their score. |

Objects are compared key by key; a missing or `None` value gives no evidence ([scoring](scoring.md)).

## Results

### Match

A pair of records and why they match.

| Attribute | Type | Meaning |
| --- | --- | --- |
| `left_id`, `right_id` | `RecordId` | The two records. |
| `score` | `float` | In `[0, 1]`. Ranks pairs; not a probability. |
| `kind` | `"exact"` or `"candidate"` | `"exact"`: equal on every compared field after normalization. |
| `field_scores` | `dict[str, float \| None]` | Similarity per field; `None` when the field gave no evidence. |
| `reasons` | `list[str]` | The signal behind each field's score, such as `"name: trigrams"`. |
| `conflicts` | `list[str]` | Fields that differ. |
| `coverage` | `float` | Share of the schema's weight that gave evidence. A low coverage means few fields were compared. |
| `probability` | `float` or `None` | With `min_probability`: how likely the two records are one entity, by the learned weights. `None` otherwise. New after 1.0.2, like the next two. |
| `weight` | `float` or `None` | With `min_probability`: the evidence in bits, the sum of `field_weights`. Ten more bits make a pair about a thousand times more likely. |
| `field_weights` | `dict[str, float \| None]` or `None` | With `min_probability`: the bits each field adds, positive for one entity and negative against; `None` when the field gave no evidence. |

### Report

What `find`, `link` and `search` return, and `check_or_add` in `decision.report`. It is also a [table](#a-report-as-a-table) of its matches.

| Attribute | Type | Meaning |
| --- | --- | --- |
| `matches` | `tuple[Match, ...]` | Best first, up to `limit`. Made when it is first read. |
| `total_matches` | `int` | All matches found, including those beyond `limit`. |
| `processed` | `int` | Records processed. |
| `candidates` | `int` | Pairs scored. With `min_probability`, pairs read, most of them rejected without being scored; a pair that several fields propose can count several times. |
| `generation` | `int` | Index version: it increases with every change. |
| `config_fingerprint` | `str` | As in `config()`. |
| `search_profile` | `"exhaustive"`, `"bounded"` or `"approximate"` | How the search ran. |
| `candidate_truncated` | `bool` | A work limit was reached: matches may be missing. |
| `output_truncated` | `bool` | More matches than `limit`. |
| `warnings` | `tuple[str, ...]` | The above, explained. |
| `weights` | `Weights` or `None` | With `min_probability`: what was learned from the records. New after 1.0.2. |

#### A report as a table

A `Report` has an `__arrow_c_stream__` method, so that any library that reads the Arrow C stream takes it as a table, one row per match, without making the `Match` objects: `polars.DataFrame(report)`, `pyarrow.table(report)`, `pandas.DataFrame.from_arrow(report)` from pandas 3, or `from report` in a DuckDB query. New after 1.0.2.

| Column | Arrow type |
| --- | --- |
| `left_id`, `right_id` | `int64`, or `large_utf8` when the IDs are texts |
| `score`, `coverage` | `float64` |
| `kind` | `large_utf8` |
| `field_scores` | a struct of one `float64` per field, null without evidence |
| `reasons`, `conflicts` | lists of `large_utf8` |
| `probability`, `weight` | `float64`, only with `min_probability` |
| `field_weights` | a struct as `field_scores`, only with `min_probability` |

- **Same values** as the attributes of [`Match`](#match), in the same order. A report without matches gives the same columns and no row.
- **Batches.** The rows come in batches of 65,536, each made when it is asked for and owned by who reads it. The report can be read again, as a table or as `matches`.
- **IDs of both types** in one column, integers and texts, raise `InvalidParameterError`: read `matches`.
- **Copies.** A report that was pickled, copied or made by `dataclasses.replace` keeps its `matches` but is not a table: it raises `InvalidParameterError`. To keep some matches, filter the table.
- **`vars(report)`** lacks `matches` until it is read; `dataclasses.asdict(report)` always has it.

### Weights

What each field's similarity weighs, learned from the records of one report ([learned weights](scoring.md#learned-weights)). New after 1.0.2.

| Attribute | Type | Meaning |
| --- | --- | --- |
| `fields` | `dict[str, dict[str, float]]` | For each field, the bits its similarity adds when the two values are `equal`, `close`, `partial` or `different`. An equal value then weighs more or less by how common it is. |
| `prior` | `float` | Bits before any evidence: how unlikely two records taken at random are one entity. |

### Groups

What `group` returns.

| Attribute | Type | Meaning |
| --- | --- | --- |
| `exact` | `tuple[tuple[RecordId, ...], ...]` | Records equal on every compared field after normalization. |
| `groups` | `tuple[Group, ...]` | Records every pair of which reaches `min_score`, or with `min_probability`, proposed entities. An exact group usually appears here too. |
| `qualifying_pairs` | `int` | Pairs reaching the minimum. |
| `split_pairs` | `int` | Qualifying pairs whose records ended in different groups. |
| `processed`, `candidates`, `config_fingerprint`, `search_profile`, `candidate_truncated`, `warnings`, `weights` | | As in `Report`. |

### Group

| Attribute | Type | Meaning |
| --- | --- | --- |
| `members` | `tuple[RecordId, ...]` | In input order. |
| `min_score` | `float` | The lowest score among its pairs. |
| `probability` | `float` or `None` | With `min_probability`: the mean probability of its pairs, those below the minimum included. New after 1.0.2. |

### MergedRecord

What `merge` returns for each group.

| Attribute | Type | Meaning |
| --- | --- | --- |
| `members` | `tuple[RecordId, ...]` | The group. |
| `record` | `dict` | One value for each field of its records, `None` when no member has one. |
| `sources` | `dict[str, tuple[RecordId, ...]]` | For each field but the ID, the members that hold the value kept. Empty for a missing value, and for one that a function made. |
| `discarded` | `dict[str, tuple]` | The other values, for the fields whose members disagree. The ID, or the object that holds it, is not listed. |

### Decision

What `check_or_add` returns.

| Attribute | Type | Meaning |
| --- | --- | --- |
| `status` | `"inserted"`, `"matched"` or `"review"` | `inserted`: nothing reached `min_score`, the record was added. `matched`: an indexed record is equal on every field. `review`: similar records exist; nothing was added. |
| `id` | `RecordId \| None` | The added record's ID, when `inserted`. |
| `report` | `Report` | The matches the decision is based on. |

## Errors

Every error is a `UnivoError` with these attributes:

| Attribute | Meaning |
| --- | --- |
| `code` | Stable identifier of the cause, such as `record.wrong_type`. |
| `hint` | How to fix it. |
| `path` | The field concerned, if any. |
| `details` | Types, sizes and limits. |
| `documentation_url` | The code's entry in the [error catalog](errors.md). |
| `record_index` | Position of the record in a batch, if any. |
| `record_id` | Its ID, when valid. Never printed. |

| Exception | Raised when |
| --- | --- |
| `InvalidSchemaError` | The schema is inconsistent. |
| `InvalidRecordError` | A record does not satisfy the schema. |
| `DuplicateIdError` | An ID is already in the batch or the index. |
| `ResourceLimitError` | A record, batch, index or model exceeds a limit. |
| `SchemaMismatchError` | Records prepared with different schemas meet. |
| `ModelUnavailableError` | The model cannot be found, downloaded or loaded. |
| `ModelIntegrityError` | Model files fail verification. |
| `IndexCompatibilityError` | A snapshot or cache comes from another model, format or version. |
| `InvalidParameterError` | An option is out of range. Also a `ValueError`. |

Messages never contain field values.

## univo.models

Prepare models ahead of time, for instance in a container image.

```python
univo.models.download(model="default", *, hub_url=None, cache_dir=None) -> ModelInfo
univo.models.inspect(model="default", *, cache_dir=None) -> ModelInfo
```

- **`download`** downloads `model` into the cache unless it is there, verifies and loads it. Only repository and file names are sent.
- **`inspect`** describes a model already available locally, verified and loaded, without network access.

`ModelInfo` has `name`, `source` (`"hub"` or `"local"`), `repository`, `revision` (full commit), `path`, `dimension`, `backend` and `files`. Each `ModelFile` has `name`, `size` in bytes and `digest`.

From a shell:

```bash
python -m univo.models download default
```

## Version

`univo.__version__` is the installed version, such as `"1.0.2"`.

## Stability

From 1.0, Univo follows [Semantic Versioning](https://semver.org/). This page says what each 1.x release keeps compatible, and how to upgrade when a release changes scores or formats.

### Kept compatible across 1.x

- **Python API.**
  - **Names.** Every name in `univo.__all__` and in `univo.models`.
  - **Parameters.** Their parameters and defaults.
  - **Results.** The attributes of `Report`, `Match`, `Groups`, `Group`, `MergedRecord` and `Decision`.
  - **Errors.** The exception classes and their hierarchy.
  - **Additions.** A minor release may add keyword parameters with defaults, attributes and exception subclasses.
  - **Removals and renamings.** These wait for 2.0, after a deprecation warning in a 1.x release.
- **Error codes.** The `code` of each error, such as `limit.pair_count`, and its kind. Messages and hints may be reworded.
- **Explanations.** `Match.reasons` holds `"<path>: <signal>"` with a signal of `missing`, `edit_distance`, `trigrams`, `exact`, `keys`, `semantic` or `acronym`, and `"<path>: normalized (<steps>)"` for exact matches. `Match.conflicts` lists the paths of contradicting fields. `search_profile` is `exhaustive`, `bounded` or `approximate`.
- **Completeness.** Without a reported limit (`candidate_truncated`, `output_truncated`) and outside the explicit approximate profile, search returns exactly what the exhaustive oracle returns.
- **Hard rules.** Partitions, vetoes, typed IDs and required fields.

### May change in a minor release

Each change is announced in the [release notes](https://github.com/leopoldch/univo/releases).

- **Scores.** Raising `SCORING_VERSION` changes the scores of some pairs, as version 4 did for names with distinct words. Rankings stay explained; thresholds calibrated on an earlier version should be checked again.
- **Learned weights.** How `min_probability` reads similarities, learns weights and finds candidates: probabilities and matches may change, as scores do.
- **Merged records.** Which of several equally common texts `merge` keeps.
- **Suggested schemas.** The rules of `suggest_schema`: write the schema you chose in your program to keep it.
- **The default model.** It is pinned by revision and checksums. A new default model is a minor release. Existing snapshots keep the model they were built with: `Finder.load` uses the pinned model recorded in the snapshot, not the current default.
- **Messages, hints and warning texts.**

### Not covered

- **Internals.** The Rust crates, which are not published, and private modules such as `univo._univo` and `univo._api`.
- **Exact numbers.** Performance figures, which budgets test on a reference machine. `stats()` byte estimates. `config_fingerprint` values.

### Upgrading

1. **Read the release notes** for the versions in between.
2. **Rebuild snapshots that a release refuses.** A snapshot records its format, normalizer, scoring and search versions, its schema, and the identity of its model: repository, revision and file checksums. `Finder.load` refuses it with `IndexCompatibilityError` when one of the four versions differs from the running release, in either direction, or when the model files it loads do not match the recorded identity. There is no silent migration. These versions change independently of the package version: a snapshot can survive an upgrade, and an older release loads a newer snapshot when they all match, unless the snapshot uses a `Finder` option the older release lacks (`InvalidParameterError`, code `parameter.invalid_option`). Snapshots keep only normalized selected fields, so rebuild from the original records: create the `Finder` with the same schema, `add` the records, then `save`.
3. **Keep the snapshot's model available.** Loading a semantic snapshot needs its recorded model, in the cache when offline, even after the default model changed.
4. **Check calibrated thresholds** when `SCORING_VERSION` changed, on the same labelled data as before.
