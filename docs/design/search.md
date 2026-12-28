# Search

`SearchIndex` finds the records whose score against a query reaches a minimum, using the scoring of [pairwise scoring](../reference/scoring.md). It gathers candidates through one lane per field, then scores them, and returns exactly what scoring every record of the query's partition would return. Python reaches it through `Finder`.

```rust
use std::sync::Arc;
use univo_embed::Embedder;
use univo_engine::{SearchIndex, SearchOptions};

let model: Arc<dyn Embedder> = Arc::new(embedder);
let mut index = SearchIndex::new(schema, 1_000_000, Some(model))?;
index.add(records)?;
let result = index.search(&query, SearchOptions { min_score: 0.8, limit: 10, max_entries: 1 << 20 })?;
for found in &result.matches {
    println!("{} {:?}", found.slot, found.comparison.score);
}
```

## Why the result is complete

A record's score is a weighted mean of its field similarities, so a score of at least `s` needs at least one field with a similarity of at least `s`. Each lane finds every record that can reach `s` on its field:

| Field | Lane | Why it finds every candidate |
| --- | --- | --- |
| Text, lexical, hybrid or edit | [Trigram index](lexical-search.md) | Complete for the field's similarity at any threshold |
| Text, semantic | [Vector search](vector-search.md) over the query's partition | Scans every embedding |
| Exact scalar or list | Records with an equal value | The similarity is 1 for an equal value, 0 otherwise |
| Exact object | Records sharing one equal leaf, or both empty | A positive similarity needs an equal leaf |
| Any text, when `s ≤ 0.9` | Records whose text is the acronym of the query's words, or whose words the query's text abbreviates | Such a pair shares one key: the acronym on one side equals the initials of the other |

Two more rules complete the guarantee:
- **Rounding.** Lanes use `s·(1 − 10⁻⁶)`, so that rounding in the weighted mean never drops a record that reaches `s`. The margin is relative, so it stays positive even for the smallest positive minimum.
- **Exact records.** Records equal to the query on every field are always included, through the [exact index](exact-index.md), whatever the work limit.

Every candidate is then scored with `compare_with_vectors`:
- vetoed pairs and records of other partitions are never returned;
- records with the query's typed ID, or the query's own slot, are excluded.

## Two sources

`link` adds both sources to one temporary index, the first one before the other, and remembers where the second begins ([`begin_second_source`](../../crates/univo-engine/src/search/mod.rs)). Reports read each pair once, from its earlier record: with two sources, that is a record of the first with those of the second, whose slots all come after.

- **By score**, the records of the first source are searched, and only those of the second are filed in the [join](lexical-search.md#all-pairs) of a text field. By meaning, a block of the first is compared with the vectors of the second.
- **By probability**, a record still finds those of [more common classes](#pairs-by-value), whichever its source, but only those of the other source. Inside a class, the records of the first source find those of the second, which read nothing.
- **IDs** are unique inside a source only, and equal ones do not exclude a pair.
- **Left as it is.** Alike values are looked for among those of both sources, and pairs of long texts inside a source are found, then dropped.

## Contract

- **`search(query, options)`** embeds the query's semantic fields with the index's model. `search_slot(slot, options)` searches for a stored record and reuses its stored embeddings.
- **The oracle:** `search_exhaustive` and `search_slot_exhaustive` score every record of the query's partition. That costs `O(n)` per query and `O(n²)` for all pairs, without ever building a pairwise matrix.
- **Options:**
  - `min_score` must satisfy `0 < min_score ≤ 1` (`parameter.threshold`);
  - `limit` bounds the matches returned, while `total_matches` counts them all;
  - `max_entries` bounds the index entries each lexical, value or acronym lane reads. When a lane reaches it, `truncated` is set and matches may be missing. The exact lane and the semantic scan are not limited.
- **Order:** highest score first, then typed ID (strings before integers), then slot.
- **Memory:** every match is counted, but only the best `limit` are kept, in a bounded heap, and only those are explained: candidates are scored without per-field explanations. A group of 100,000 duplicates with `limit = 10` keeps ten explanations, not 100,000; ranking costs `O(M log limit)` for `M` matches.
- **Diagnostics:** `candidates` counts the records scored; `lanes` counts the candidates each lane proposed.
- **Adding records:** `add(records)` embeds the batch and makes every check before storing anything, so on error the index is unchanged. The checks are: schema, unique typed IDs, the record limit, and the model of the new embeddings against the stored ones (`state.model_mismatch` if the embedder changed).
- **Queries:** a query's embeddings are checked against the model of the stored ones in the same way. Slots beyond the records return `limit.index_capacity`.
- **Model:** a schema with semantic fields needs a model (`model.unavailable` otherwise).
- **Record limit:** at most 2³² records (`limit.index_capacity`).

## Cost

Standard workload:
- 100,000 records: ID, tenant, a name of about 20 characters, a semantic description of 30 words;
- one record in ten is a near-duplicate of the previous one;
- synthetic embeddings of 256 dimensions;
- search of a stored record at a minimum score of 0.8, `limit = 10`, Apple M2, one thread.

Each scenario runs five independent repetitions (index rebuilt each time) of 1,000 queries after a warmup. The figures are the median repetition.

| Scenario | Median | p95 (range over 5) | p99 | Budget (p95) |
| --- | --- | --- | --- | --- |
| 1 partition | 5.9 ms | 9.9 ms (9.8–10.1) | 11.9 ms | 25 ms |
| 10 partitions | 1.7 ms | 2.2 ms (2.2–2.2) | 2.5 ms | 25 ms |
| 1 partition, queries from a group of 10,000 identical records | 7.6 ms | 8.0 ms (8.0–8.1) | 8.3 ms | 20 ms |

- **Group scenario.** Each query scores the 9,999 other members, all matches, and keeps ten.
- **Specification.** It allows 50 ms at the p95 with four threads.
- **Where the time goes.** Most of it goes to the semantic scan (about 2.5 ms per 100,000 vectors) and the lexical lane.

**Build and memory.** Building the indexes for 100,000 records takes about 0.18 s with synthetic embeddings; encoding with the default model adds about 47 µs per distinct description on one thread. The estimated heap of the indexes is about 115 MiB: every lane, the exact index and the ID set, most of it the 98 MiB of embeddings. Records and the model are not counted.

**Lower minimum scores cost more.** The lexical lane's cost rises sharply below 0.8 ([lexical candidates](lexical-search.md)). The semantic scan stays linear in the partition until an approximate index replaces it (U-016).

## Validation

- `crates/univo-engine/tests/search_oracle.rs`: search equals the exhaustive oracle, matches and counts, on stored records and new queries.
  - **Data:** minimum scores from 0.2 to 1; a partition; typed IDs; a hybrid name with typos and with acronyms of its words; a hostname with blank values; a discriminant SKU; nested objects that can be empty or null; a semantic description, some without known tokens; indexing in two batches.
  - **Mutation checks:** removing the lexical, semantic, value or acronym lane, nested object leaves, or the empty-object key makes the tests fail. So does reading the acronym lane only below 0.5, looking up a key under its own role, ignoring partitions in its keys, or omitting it for semantic fields.
  - **Also covered:**
    - ranking and limits, including a group of a thousand identical records with limits from 0 to 500;
    - work limits that keep exact matches and report truncation;
    - invalid minimum scores, and minimum scores as small as `10⁻⁴⁰` with a subnormal cosine;
    - foreign schemas, missing models, oversized limits, and slots up to `usize::MAX`;
    - failed batches, and an embedder whose descriptor changes, leaving the index unchanged.
  - A reversed ID order in the bounded heap makes the tests fail.
- `crates/univo-engine/tests/search_budget.rs` enforces the budget in release builds.

## Pairs by value

`find` with `min_probability` does not search every record. Whether two values are alike depends on the values only, and many records share them: a million persons have tens of thousands of first names. The report (`crates/univo-engine/src/weighted/pairs.rs`) therefore works on distinct values:

1. **Number the values** of each field, within each partition.
2. **Choose what each record reads.** A pair needs a number of bits, and a field gives at most so many at each level: equal, close or partly alike. A record leaves out levels of some fields as long as all it leaves out adds up to less than a pair needs, so that a pair that reaches the minimum agrees on something that is read. Among those choices it takes the least expected cost, by dynamic programming over the bits left out: the cheapest choice is kept for each of 64 ranges of them, with their exact sum. The cost of a level is the number of records it proposes, known for equal values and estimated from chance agreement for the others, plus the cost of finding the alike values, measured on a join of at most 16,384 of them.
   - **By class of the other record.** A field that both records hold and that proposes nothing differs, and takes bits away. The others are therefore grouped by the fields they hold: the fifteen most common sets, and the rest together, which are only counted on for the fields they all hold. A record chooses once for each class, the largest first, and a search made for one is free for the next.
   - **From the rarer class.** A pair is found from one of its records: the one of the rarer class, or the earlier one inside a class. The loose likenesses that unusual records ask for are then searched by those few records, not by all the others.
   - **Plans.** Records of a class whose values weigh and repeat alike, in half bits rounded up and powers of two, share one choice.
3. **Find the alike values** of each field from one [join](lexical-search.md#all-pairs) of its distinct values, plus their acronyms and the texts that [hold their words](#held-words), before any record is compared. They are kept, 8 bytes for each pair of values, unless they exceed sixteen per record: they are then read as they are found. When most values are searched from one likeness, or when it costs little, each finds only the later ones, for both. The short ASCII texts of a field are copied next to each other, with their words (`crates/univo-core/src/compact.rs`): comparing two values then reads a few bytes instead of two records, with the arithmetic of the comparator. Any other text, and any pair whose trigrams may say more than its edits, goes through the comparator itself.
4. **Read long lists through a second field.** The records of a common value, such as a city, grow with the data, and each would read all the others. Sharing that value is not enough for a pair, so what is still missing must come from the other fields: a record chooses among them again, as in step 2, and reads only the records of the list that also agree on one of those (`crates/univo-engine/src/weighted/pairs/both.rs`).
   - **How.** The records of a list of 512 or more are filed by their value of the second field, the first time one asks: the alike values, known from step 3, are then looked up. Where they are not all known, a join whose keys hold both the common value and the text finds them, for the fields where it is expected to read less than a tenth of a list. Such a join costs as much as reading about 80 records of a list for each record it files, so it is built only when it spares more: up to 512 records of these lists choose what they would read with the joins and without each one, and the least useful join leaves until every one left pays for itself. Two values that share an acronym, or of which one holds the words of the other, are added, as everywhere.
   - **When.** Only for the lists where the estimated cost is below that of reading the list, and only if the levels that cannot be looked up may be left out. Otherwise the list is read as follows.
   - **Once.** A pair that agrees on several second fields is kept by the first of them only.
5. **Bound, then compare.** The lists of equal and alike values are read record by record. The short ones of the values alike a common one, its misspellings for the most part, are first copied one after the other, about 2,048 records at a time. A record first marks, in a table per field, the values known to be alike its own: the number of another record's value then gives the level of the field, without reading a text. Where the alike values are not all known, the sizes and signatures of the texts tell whether they may be close, or partly alike. A level that an earlier lane reads rules the pair out: that lane finds it. Numbers, sizes and signatures are copied in the order of the lists, for the time a field is read, and compared 32 records at once. The copied texts then tell the level of each field that is left, one at a time, until the pair can no longer reach the minimum. Only pairs that may still reach it are compared, with the same functions as everywhere else.

The pairs, scores and probabilities are those of reading every lane of every record: the choice changes the time only. A schema with a semantic field, a record with an object, and an explicit `max_entries`, which counts the entries of a search, use a search per record instead.

`crates/univo-engine/tests/weighted_find.rs` compares both on texts, codes, blanks, acronyms, vetoes, removed records and two partitions, from a hundred to thousands of records, for minimum probabilities from 10⁻⁶ to 1. The tests fail when bits left out are under-counted, when the acronyms are not read, when the bounds ignore them, and when a pair found by two fields is kept twice. A test of the module does the same with more sets of missing fields than there are classes, the alike values kept or not, and every list read through a second field whatever it costs.

### Held words

Learned weights take a text whose words another one holds for a [partial likeness](../reference/scoring.md#held-words). Neither the joins nor the bounds on letters know such pairs, so they are listed apart, once, before the weights are learned (`crates/univo-engine/src/weighted/contained.rs`):

1. The words of each text give one hash.
2. Each run of words of a longer text gives a hash too, at most 135 for 16 words. A filter of 32 bits for each record drops nearly all those that are no whole text.
3. What is left is sorted by hash. Runs that more than 20 records of one partition hold are dropped: a common text says nothing, and would list thousands of others. A text then finds those that hold it, and those it holds, by looking hashes up.

- **Cost.** It follows the words of the records, not the pairs: 36 ms for the six fields of 300,000 persons on 16 threads. A report on 300,000 and 1,000,000 synthetic persons takes 2.5% and 1.4% longer with the rule than without.
- **The limit of 20 records.** Chosen on the validation halves of `restaurants`, `chicago` and `historical_50k`, the last one also with the full name next to its two parts. Without a limit, that schema fell from an F1 of 0.926 to 0.867 for its groups at a minimum of 0.3, and took five times longer: the first names alone, in the full names of thousands, were taken for a likeness, on top of the equal first names. From 12 to 40 records the results hardly move, and all are above those without the rule.
- **Confirmed by the other fields** (`crates/univo-engine/src/weighted/held.rs`). The candidates of the learning are read once, such pairs with a code of their own, and the weights are fitted twice: without the rule, to see what the other fields say of these pairs, then with it in the fields that pass. On generated tables, names beside a city, half of whose longer forms were subsidiaries, fell from a precision of 1.00 to 0.40 when the rule applied everywhere. The other fields gave their pairs a mean probability of at most 0.04, against 0.11 to 0.59 in the fields where the rule helps on the validation halves of `restaurants`, `chicago` and `historical_50k`. The bar is 0.1: there, those three keep all they gained, and the generated tables get back the precision they had without the rule. At 0.2 `restaurants` loses 5 points, at 0.35 all of its gain.
- **Bounds.** The number of a value in such a pair carries a mark. Two marked values are never ruled out by their letters: their words are compared.
- **When.** Every search from a partial likeness reads the lists: the learning, the alike values, the second fields and the search per record. Reports by score never build them. They are dropped when a record is added or removed.
- **Tests.** The lists against every pair of texts, as records come and go; the pairs of a report, whatever is kept or read through a second field, against every lane of every record. They fail for each of 14 defects planted in these steps.

Semantic fields can use optional [HNSW routing](approximate-search.md). The dense default
and exhaustive oracle remain complete within their declared limits. Reports
using a graph expose `approximate` even without observed saturation; the
exact/lexical union and core reranking remain. Snapshot reconstruction and
compaction can change approximate recall without changing logical generation.
