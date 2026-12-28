# Guide

Everything you need to use Univo, on one page: find duplicates, keep the matches your rules forbid out, and check new records as they arrive. Every option is listed in the [API reference](reference/api.md).

## Install

```bash
pip install univo
```

Python 3.11 or later, on Linux, macOS and Windows, x86-64 and ARM. The wheel has no Python dependency and needs no compiler.

## Find duplicates in a list

```python
from univo import Finder

names = ["Northwind Traders", "Contoso", "Northwnd Traders", "NORTHWIND TRADERS"]
for match in Finder().find(names).matches:
    print(names[match.left_id], "~", names[match.right_id], round(match.score, 2))
```

```text
Northwind Traders ~ NORTHWIND TRADERS 1.0
Northwind Traders ~ Northwnd Traders 0.94
Northwnd Traders ~ NORTHWIND TRADERS 0.94
```

`find` returns every pair scoring at least `min_score` (0.8 by default), best first. A score ranks pairs from 0 to 1. **It is not a probability**: choose your threshold on your data ([best practices](#best-practices)).

## Describe your records

A `Schema` says which fields to compare, how, and which records can never match. Nested fields are reached with dots.

```python
from univo import Exact, Finder, Schema, Text

schema = Schema(
    id_field="id",
    partition_by=["tenant"],
    fields={"name": Text(), "address.city": Text(), "vat": Exact(conflict="reject")},
)
records = [
    {"id": 1, "tenant": "shop", "name": "Northwind Traders SAS", "address": {"city": "LYON"}, "vat": "FR401"},
    {"id": 2, "tenant": "shop", "name": "Northwind Traders", "address": {"city": "Lyon"}, "vat": "FR401"},
    {"id": 3, "tenant": "shop", "name": "Northwind Traders", "address": {"city": "Lyon"}, "vat": "FR999"},
    {"id": 4, "tenant": "bank", "name": "Northwind Traders", "address": {"city": "Lyon"}, "vat": "FR401"},
]
for match in Finder(schema=schema).find(records).matches:
    print(match.left_id, match.right_id, round(match.score, 2), match.reasons)
```

```text
1 2 0.94 ['name: trigrams', 'address.city: edit_distance', 'vat: exact']
```

Record 3 has another VAT number, and record 4 belongs to another tenant: neither can match, however alike they look.

| Field | Compares | Use it for |
| --- | --- | --- |
| `Text()` | Spelling: edit distance and shared trigrams, ignoring case | Names, addresses, titles, short text with typos |
| `Text(mode="edit")` | The share of characters to change, at any length, and nothing else | [Copies with typos](#copies-with-typos): messages, news, names whose numbers do not tell them apart |
| `Text(mode="semantic")` | Meaning, with a local model | Descriptions and rewordings ([models](#semantic-fields-and-models)) |
| `Exact()` | Equality: codes, numbers, emails, booleans, lists, objects | Identifiers and values that are right or wrong |
| `Exact(normalizer="hostname")` | Equality, ignoring ASCII case and a trailing dot | Hostnames and domains |

- **Vetoes.** `Exact(conflict="reject")` makes a difference rule out the pair, whatever its score: tax numbers, environments, product variants.
- **Partitions.** `partition_by` compares only records with the same values: tenants, countries, customers. Each search then reads only its partition.
- **Missing values.** `None`, an absent field or a blank text gives no evidence either way. In an `Exact` field, `""` is a value like any other.
- **Weights.** `Text(weight=2.0)` counts a field twice as much as the others.
- **IDs.** `id_field` names the field holding each record's ID, `str` or `int`. Without it, a record's ID is its position in the input.

Values can be strings, integers, floats, booleans, `None`, lists and dicts. Fields outside the schema are ignored and records are never modified. Text is compared in Unicode NFC and case folded, but whitespace is compared as it is. Five-letter acronyms and longer, such as "NIOSH", match their full names.

An accent counts as an edit: "José" and "Jose" are 0.75 alike. When one of your sources drops accents, remove them everywhere first:

```python
import unicodedata


def without_accents(text: str) -> str:
    letters = unicodedata.normalize("NFD", text)
    return "".join(letter for letter in letters if not unicodedata.combining(letter))


print(without_accents("Société Générale"))
```

```text
Societe Generale
```

### Start from a suggested schema

*New after 1.0.2.*

With a table you do not know yet, `suggest_schema` reads it and proposes the fields:

```python
from univo import Finder, suggest_schema

people = [
    {"id": 1, "name": "Ada Lovelace", "email": "ada@example.org", "city": "London", "vip": None},
    {"id": 2, "name": "Ada Lovelase", "email": "ada@example.org", "city": "London", "vip": None},
    {"id": 3, "name": "Alan Turing", "email": "alan@example.org", "city": "Wilmslow", "vip": None},
]
suggestion = suggest_schema(people)
print(suggestion)
finder = Finder(schema=suggestion.schema)
```

```text
Schema(
    id_field="id",
    fields={
        "name": Text(),  # texts
        "email": Exact(),  # emails, equal in the same case only
        "city": Text(),  # texts
    },
)
# Left out:
# "vip": no value
```

What it prints is code: copy it into your program, then edit it. It knows the shape of the values, not their meaning, so add yourself what makes two records different (`Exact(conflict="reject")`) or never comparable (`partition_by`), and `Text(mode="semantic")` where wording varies. Dates are left out: convert them to text first. Put emails in one case. Remove codes that number the rows, such as an order number, or an ID that a few records repeat: compared, they say that two copies differ, and a mean score then finds nothing. To change a field in code, start from `suggestion.schema.fields`, a dict. Then `finder.group(people, min_probability=0.9)` on a real table with several fields, or a `min_score` when a single field is left ([rules, and what they were measured on](design/suggested-schema.md)).

## Copies with typos

*New after 1.0.2.*

The default comparison is made for names: it lowers the score of two names that each have a word of their own, since they are often two entities, and compares texts of more than 64 characters by their shared trigrams, of which one typo changes three. To find edited copies of a text, compare by edit distance alone:

```python
from univo import Finder, Schema, Text

report = Finder(schema=Schema(fields={"text": Text(mode="edit")})).find(
    [
        {"text": "Oil prices rose on Monday after two producers cut their exports by a tenth."},
        {"text": "Oil price rose on Monday after two producers cut ther exports by a tenht."},
        {"text": "Oil prices fell on Friday after two producers raised their output."},
    ],
    min_score=0.85,
)
print([(match.left_id, match.right_id, round(match.score, 2)) for match in report.matches])
```

```text
[(0, 1, 0.95)]
```

- **The score** is 1 minus the characters to insert, remove or replace, divided by the length of the longer text. At 0.85, a text of 20 characters may have three edits.
- **Threshold.** 0.85 gave the best balance on names, places and news texts ([benchmarks](benchmarks.md#larger-sizes-on-linux)). For many long texts, 0.9 is faster: five times at 1,000,000 news texts. Cost also grows with the length of the texts, and below 0.8 quickly: 5,000 texts of 1,000 characters take 0.5 s at 0.85 and 5,000 of 2,000 take 5 s, as do 20,000 news texts at 0.75, against 0.1 s at 0.85 ([measurements](development/performance.md#longer-texts)). For articles, start at 0.9.
- **Other fields.** A pair whose `Exact` field is equal is compared in full, however far apart its texts: put a language or a category in `partition_by` instead.
- **What it gives up.** Acronyms, words in another order and distinct words mean nothing to it: "Air Max size 42" and "Air Max size 43" are 0.93 alike, where the default gives 0.75. In both modes, one changed digit in a number of five digits or more is a typo: "Invoice 10482" and "Invoice 10483" are 0.92 alike. Compare numbers that identify a record with `Exact(conflict="reject")`.

## Give a table

*New after 1.0.2.*

`find`, `link`, `group`, `add` and `upsert` also take a table: a pandas or Polars DataFrame, a PyArrow table or a DuckDB relation. Each row is a record, and each column a field:

```python
import polars as pl

from univo import Finder

customers = pl.DataFrame(
    {"id": ["a", "b", "c"], "name": ["Northwind Traders", "Contoso", "Northwnd Traders"]}
)
report = Finder(id_field="id", fields=["name"]).find(customers)
print(pl.DataFrame(report).select("left_id", "right_id", "score").rows())
```

```text
[('a', 'c', 0.9411764740943909)]
```

- **Same results as dicts.** A table gives the report its rows would give as dicts, faster and with less memory: the dicts are never made. One difference helps: a missing value that pandas shows as NaN is a missing value in a table, but an error in a dict.
- **Files.** Open them with the library you use, such as `duckdb.sql("from 'customers.parquet'")` or `pl.read_csv("customers.csv")`.
- **Columns.** The schema's columns must be in the table; the others are ignored. A null is a missing value. Convert dates, times and decimals to text or numbers first, such as `select born::varchar as born, price::double as price` in DuckDB, whose `1.5` and sums of integers are decimals. A dot in a path means a nested field: rename a column such as `address.city`.
- **A table back.** A report is itself a table of its matches: `pl.DataFrame(report)`, `pa.table(report)`, `pd.DataFrame.from_arrow(report)` from pandas 3, or `duckdb.sql("from report")`, which can write it to a file. For many matches it is much faster than reading `report.matches`, and takes much less memory ([columns](reference/api.md#a-report-as-a-table)). Some columns are nested: for a CSV file, choose flat ones first, such as `left_id`, `right_id` and `score`.
- **Row numbers.** Without `id_field`, IDs are positions in the table, not the labels of a pandas index: read them with `df.iloc`.
- **One record.** `search` and `check_or_add` take a dict: `row.to_dict()` in pandas, `df.row(0, named=True)` in Polars. `remove` takes IDs: `finder.remove(df["id"])`, or `table["id"].to_pylist()` in PyArrow.
- **Series.** Without a schema, a column of texts is a list of records: `Finder().find(customers["name"])`.
- **pandas** needs PyArrow for this, and says so when it is missing.

Univo depends on none of these libraries: it reads any object that exports the [Arrow C stream](https://arrow.apache.org/docs/format/CDataInterface/PyCapsuleInterface.html).

## Pairs or groups

`find` returns pairs. `group` returns groups of records to review together:

```python
from univo import Finder, Schema, Text

finder = Finder(schema=Schema(id_field="id", fields={"name": Text()}))
groups = finder.group(
    [
        {"id": 1, "name": "Acme Corporation"},
        {"id": 2, "name": "ACME corporation"},
        {"id": 3, "name": "Acme Corporatoin"},
        {"id": 4, "name": "Globex"},
    ]
)
print(groups.exact, [group.members for group in groups.groups])
```

```text
((1, 2),) [(1, 2, 3)]
```

- **`groups`**: every pair inside a group reaches `min_score`. If A matches B and B matches C but A does not match C, the chain stays open: similarity is not transitive.
- **`exact`**: records equal on every compared field after normalization.
- **`split_pairs`** counts matching pairs left in different groups; `find` shows them.

Neither `find` nor `group` stores the records.

With several fields, `group(records, min_probability=0.9)` proposes [entities](design/groups.md#entities) instead, by weights learned from the records.

## One record for each group

*New after 1.0.2.*

`merge` proposes one record for each group, and says where each value comes from. You choose the groups: those of a report, or the ones you kept after review.

```python
from univo import Finder, Schema, Text

people = [
    {"id": 1, "name": "Ada Lovelace", "phone": "555-0100", "city": "Paris", "seen": 2019},
    {"id": 2, "name": "Ada Lovelace", "phone": None, "city": "London", "seen": 2024},
    {"id": 3, "name": "Ada Lovelase", "phone": "555-0100", "city": None, "seen": 2021},
    {"id": 4, "name": "Alan Turing", "phone": None, "city": "Wilmslow", "seen": 2020},
]
finder = Finder(schema=Schema(id_field="id", fields={"name": Text()}))
groups = finder.group(people)
merged = finder.merge(people, groups, rules={"city": "newest", "seen": "max"}, newest_by="seen")
for result in merged:
    print(result.record)
    print("from", result.sources)
    print("left", result.discarded)

grouped = {member for result in merged for member in result.members}
clean = [result.record for result in merged] + [p for p in people if p["id"] not in grouped]
print([person["id"] for person in clean])
```

```text
{'id': 1, 'name': 'Ada Lovelace', 'phone': '555-0100', 'city': 'London', 'seen': 2024}
from {'name': (1, 2), 'phone': (1, 3), 'city': (2,), 'seen': (2,)}
left {'name': ('Ada Lovelase',), 'city': ('Paris',), 'seen': (2019, 2021)}
[1, 4]
```

- **Nothing is changed.** Your records stay as they are, and nothing is stored: you write the result where you want.
- **By default, the most common value** of each field. On a tie between texts, the one closest to all the others, which has the fewest typos. `rules` sets another choice for a field, `default` for all the others ([rules](reference/api.md#merge)).
- **Each field is chosen alone.** A street of one record can meet the city of another: keep an address in one field, or date both with `"newest"`.
- **Dates as text** are ordered as text: write them `2024-06-01`, or `"newest"`, `"min"` and `"max"` choose the wrong one.
- **A table** is given as dicts: `df.to_dicts()` in Polars, `df.to_dict("records")` in pandas.

## Link two lists

*New after 1.0.2.*

`link` finds the records of one list in another: a CRM and a billing export, two catalogues, new leads and known customers. It gives only pairs with one record of each, and takes the options of `find`:

```python
from univo import Finder

customers = [
    {"id": 1, "name": "Northwind Traders"},
    {"id": 2, "name": "Northwind Traders SAS"},
    {"id": 3, "name": "Contoso"},
]
invoices = [{"id": 1, "name": "CONTOSO"}, {"id": 2, "name": "Northwnd Traders"}]

report = Finder(id_field="id", fields=["name"]).link(customers, invoices, min_score=0.7)
best = {}
for match in report.matches:
    print("customer", match.left_id, "invoice", match.right_id, round(match.score, 2))
    best.setdefault(match.right_id, match.left_id)
print(best)
```

```text
customer 3 invoice 1 1.0
customer 1 invoice 2 0.94
customer 2 invoice 2 0.76
{1: 3, 2: 1}
```

- **Left and right.** `left_id` comes from the first list and `right_id` from the second. The two lists may use the same IDs for different records.
- **Same fields.** Both are read with one schema: rename the columns of one if they differ.
- **One match for each record.** `link` gives every match, best first: the first one met is the best, as `best` keeps here for each invoice.
- **Duplicates inside a list** are not reported: use `find` on it.
- **Limits.** Raise `max_records` to the size of both lists together, and `limit` above the matches expected.
- **A list that stays.** To compare records with the same list again and again, [keep an index](#keep-an-index).

## Keep an index

A `Finder` also holds an index you update and search.

```python
from univo import Exact, Finder, Schema, Text

finder = Finder(schema=Schema(id_field="id", fields={"name": Text(), "email": Exact()}))
finder.add([{"id": 1, "name": "Ada Lovelace", "email": "ada@example.org"}])

for record in [
    {"id": 2, "name": "Ada Lovelace", "email": "ada@example.org"},
    {"id": 3, "name": "Ada Lovelce", "email": None},
    {"id": 4, "name": "Grace Hopper", "email": "grace@example.org"},
]:
    print(record["id"], finder.check_or_add(record).status)
```

```text
2 matched
3 review
4 inserted
```

| Method | Does |
| --- | --- |
| `add(records)` | Adds a batch, all or nothing. |
| `upsert(records)` | Replaces records by ID, or adds them. |
| `remove(ids)` | Removes records by ID. |
| `search(record)` | Finds indexed records similar to `record`, without changing anything. |
| `check_or_add(record)` | Searches, and adds the record only if nothing reaches `min_score`. |

`check_or_add` answers `inserted` (added), `matched` (equal on every field; not added) or `review` (similar records exist; not added, your application decides). `decision.report` holds the matches. **Univo never merges or deletes records itself.**

**Threads.** One `Finder` can be shared by the threads of a process: searches run in parallel, changes one at a time, and two threads never both add the same duplicate. This does not extend to several processes or to a database: enforce uniqueness where the data lives, with a unique constraint or a transaction. `threads` sets the workers for encoding, `find`, `link` and `group`; with several processes, give each its share of the cores.

## Save and load

```python
from univo import Finder

finder = Finder()
finder.add(["Northwind Traders", "NORTHWIND TRADERS", "Contoso"])
finder.save("./company-index")

restored = Finder.load("./company-index")
print(restored.stats()["records"])
```

```text
3
```

- **What is saved.** IDs, partition keys, compared fields in normalized form, and vectors. Loading does not encode again. Changes made after `save` are lost unless you save again.
- **Compatibility.** A snapshot from a release with another format or scoring version is refused with `IndexCompatibilityError`: rebuild it from your records. A semantic snapshot reloads the exact model it was built with.
- **Safety.** Files are checksummed, not encrypted: keep them as you keep the data. One process saves at a time, and readers always see a complete snapshot. If `save` raises an error, load the snapshot to know whether the new generation was published.
- **Disk space.** Each save adds a generation and keeps older ones for open readers. When no process uses the snapshot, delete the old `g-*` directories, keeping `CURRENT` and the one it names.

## Semantic fields and models

Semantic fields compare meaning with a local [Model2Vec](https://github.com/MinishLab/model2vec) model. Records never leave the machine: the only network access is the model download, once.

```python
from univo import Finder, Schema, Text

finder = Finder(schema=Schema(fields={"description": Text(mode="semantic")}))
```

| `model=` | Uses |
| --- | --- |
| omitted or `"default"` | 15 MB, 128 dimensions, 50 languages, pinned and verified. It catches close rewordings. |
| `"org/name"` or `"org/name@revision"` | Any Model2Vec model on Hugging Face. A larger one may do better on paraphrases; measure it on your data. |
| `model_path="./my-model"` | A local directory with `config.json`, `model.safetensors` and `tokenizer.json`. |

- **When it loads.** At the first semantic operation, never at import or `Finder()`.
- **Offline.** `offline=True` never connects and uses only the cache or a local model. Prepare a machine or an image with `python -m univo.models download`.
- **Cache.** Models are kept in `UNIVO_CACHE_DIR`, or the platform's cache directory, and verified on every load.
- **Mirrors.** `hub_url=` or `HF_ENDPOINT` names a Hugging Face compatible mirror. Requests carry only repository and file names.
- **Repeated texts** are encoded once, within `embedding_cache_bytes` (4 MiB by default).

## Large datasets

- **Partition.** Search cost grows with the records of a partition: `partition_by` splits it. A search by meaning reads every record of its partition: one million names took minutes in a single partition with 1.0.2, and about 5 s in 100 partitions of 10,000, in either mode ([measurements](development/performance.md#large-partitions)).
- **Memory.** After 1.0.2, ten million names in one text field take 4.2 GiB when they are synthetic, and up to 7.9 GiB on real place names, which match more ([measured](development/performance.md#ten-million-names)). Records with several fields take about 1 KB each with `min_probability`, besides the table you give: two million fit in 16 GB, ten million do not.
- **Raise the threshold.** Fewer candidates reach 0.8 than 0.6.
- **Raise the limits.** An index holds 100,000 records by default: pass `max_records`. Going over a limit raises `ResourceLimitError`, never a silent partial result.
- **Semantic batches.** `find`, `link` and `group` with a semantic field first check a work budget: about n² vector comparisons for n records in one partition, or n × m between two lists. The default `max_semantic_comparisons=1_000_000` covers about 1,000 records per partition; raise it for larger batches.
- **Approximate semantic search.** Semantic search is exact by default. `Finder(retrieval="hnsw")` uses a graph for partitions of 10,000 records or more. It serves single searches. In our measurements it made `find` over a whole table slower than the exact scan, at 100,000 names and at 300,000, and it can miss matches: compare it with the default on your data. Reports then say `search_profile == "approximate"`.

## Decide by probability

*New after 1.0.2.*

A score is a mean of field similarities: it ranks pairs, but one threshold rarely fits records whose fields are missing or noisy. With several fields and at least a few hundred records, `find` and `link` can instead learn from the records what each field is worth, without labels, and return probabilities.

```python
from univo import Finder, Schema, Text

people = [
    {"id": 1, "name": "Ada Lovelace", "born": "1815-12-10", "city": "London"},
    {"id": 2, "name": "Ada Lovelase", "born": "1815-12-10", "city": None},
    {"id": 3, "name": "Alan Turing", "born": "1912-06-23", "city": "London"},
]
schema = Schema(id_field="id", fields={"name": Text(), "born": Text(), "city": Text()})
report = Finder(schema=schema).find(people, min_probability=0.9)
for match in report.matches:
    print(match.left_id, match.right_id, round(match.probability, 3), match.field_weights)
```

Three records are far too few to learn from: use this on a real table.

- **What is learned.** How often each field agrees between records of one entity, and by chance, and how common each value is: sharing a rare surname weighs more than sharing a large city ([learned weights](reference/scoring.md#learned-weights)).
- **Texts that say more.** "Four Seasons" and "Four Seasons Grill Room" count as partly alike here, although their score is low, when the other fields confirm that such pairs can be one entity ([held words](reference/scoring.md#held-words)). Such a match shows a low `field_scores` and positive `field_weights` for that field. "Acme" and "Acme Holdings" are told apart by a phone or a street, not by a city: give the schema a field that identifies.
- **What a match says.** `probability`, and `field_weights`, the bits each field adds for or against. `report.weights` holds what was learned.
- **When to use it.** Records with several fields, missing values, and several records per entity: on half of 50,000 such persons, `group(min_probability=0.3)` finds entities with an F1 of 0.95 where the score reaches 0.58 to 0.71 ([record benchmark](benchmarks.md#record-datasets)). On a single text field, or on free text, it has nothing to weigh: keep the score.
- **From pairs to entities.** `group(people, min_probability=0.9)` takes the same decisions and returns groups. Two records of one person may share too little to match, and a third links them: they are grouped, unless the pairs between the two sides are unlikely on average. A group is still a proposal to review: `probability` is the mean over its pairs ([how](design/groups.md#entities)).
- **What misleads it.** Fields are taken as independent. An email made from the name, or a phone compared as text, then counts too much where names repeat: compare emails, phones and codes with `Exact()`. Look at a sample of pairs before you trust a low minimum, and read `report.warnings`.
- **What stays.** Partitions and vetoes apply as before.

### Answer a few questions

*New after 1.0.2.*

When you can judge some pairs, a few answers correct the weights. `suggest` picks the pairs that teach the most:

```python
from univo import Finder, Schema, Text

people = [
    {"id": 1, "name": "Ada Lovelace", "born": "1815-12-10", "city": "London"},
    {"id": 2, "name": "Ada Lovelase", "born": "1815-12-10", "city": None},
    {"id": 3, "name": "Alan Turing", "born": "1912-06-23", "city": "London"},
]
finder = Finder(
    schema=Schema(id_field="id", fields={"name": Text(), "born": Text(), "city": Text()})
)
labels = []
for asked in finder.suggest(people, limit=10).matches:
    same = asked.right_id == 2  # show both records to a person instead
    labels.append((asked.left_id, asked.right_id, same))
groups = finder.group(people, min_probability=0.5, labels=labels)
```

- **How many.** On the 1,600 test records of the [Chicago example](examples/chicago.md), at a minimum of 0.5, 20 answers raise the F1 of the groups from 0.91 to 0.93. Choosing the minimum on known pairs gives as much without any answer. On 400 restaurants, 10 answers raise it from 0.86 to 0.88, and more do no better. On 25,000 persons with ten records each, answers do not help: the records teach enough ([measured](https://github.com/leopoldch/univo/blob/main/benchmarks/records/README.md#answers-from-a-person)).
- **Ask in rounds.** Give the answers back to `suggest` every 5 or 10 pairs: the next questions depend on them.
- **Keep the labels.** They are tuples of IDs, or lists once read back from JSON: save them, and give them again with new records. Set `id_field` for that: without it IDs are positions, and one row added at the top makes every label name other records.
- **Give both answers.** Duplicates you already know, all `True`, can push the weights too far: on one table of 3,000 persons, 20 of them lowered the precision from 0.97 to 0.63. Add the answers to what `suggest` asks, yes and no.
- **They correct weights, they do not decide pairs.** A pair you refused may come back if it looks like true ones ([labels](design/labels.md)).

## Read a report

| Attribute | Means |
| --- | --- |
| `matches` | Best first, up to `limit`. |
| `total_matches` | All matches found, including those beyond `limit`. |
| `output_truncated` | More matches than `limit`. |
| `candidate_truncated` | A work limit (`max_entries`) was reached: matches may be missing. |
| `search_profile` | `"exhaustive"`, `"bounded"` (the default search, complete unless truncated, except at a [very low `min_probability`](reference/scoring.md#learned-weights)) or `"approximate"`. |

Each `Match` explains itself: `field_scores`, `reasons`, `conflicts`, and `coverage`, the share of the schema that gave evidence. **A high score with a low coverage rests on few fields**, for example a shared first name when everything else is missing.

Errors carry a stable `code` and a `hint`; every code is in the [error catalog](reference/errors.md).

## Best practices

**Describe the records.**

- **Compare the fields that identify a record.** Adding an address, a phone number or a code raises recall at the same precision: from 69% to 77% on the [Chicago example](examples/chicago.md).
- **Turn hard rules into vetoes and partitions** rather than hoping scores keep records apart.

**Prepare the values.**

- **Clean formats that differ between sources.** Collapse spaces, and keep the digits or a canonical form of phone numbers and codes.
- **Leave missing values missing.** A placeholder such as `"N/A"` or `"0000"` is a value: records sharing it look alike.

**Choose the threshold.**

- **Measure on labelled pairs from your data.** Label a few hundred pairs across the score range, keep half to choose the threshold and half to check it.
- **Decide what an error costs.** Favour precision for automatic actions, recall for a review queue.
- **Check the coverage** of matches when many values are missing.

**Act on the results.**

- **Review before merging.** A match is a proposal with its reasons.
- **Check new records as they arrive** with `check_or_add`, and save the index with `save`.
- **Read the report flags** before trusting that nothing was missed.
