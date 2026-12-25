# Pairwise scoring

How two prepared records are compared, field by field, into a score, a coverage and a list of contradictions. It combines lexical signals and semantic similarity. The rules are versioned by `SCORING_VERSION`, now 4: any change in a similarity, a signal or a score increments it. Version 3 adds acronym evidence, version 4 distinct words; snapshots saved with an earlier version are refused and must be rebuilt from the records.

Scores rank pairs. **They are not probabilities**, and no threshold is defined here: thresholds are calibrated on a separate dataset ([benchmarks](../benchmarks.md#name-quality)). [Learned weights](#learned-weights) combine the same field similarities another way, into a probability learned from the records of one report or of an index.

## Comparing two records

`compare(schema, left, right)` takes two records prepared with the same schema; `compare_with_vectors` also takes the embeddings of their semantic fields, as the engine computes them (see [vector search](../design/vector-search.md)). Without embeddings, semantic fields give no evidence.

- Records of different partitions are never compared: the result is `None`.
- Records prepared with another schema are refused with `state.schema_mismatch`.

Otherwise each field yields a similarity in `[0, 1]`, or no similarity when it gives no evidence.

| Field | Similarity | Signal |
| --- | --- | --- |
| absent, null or blank on at least one side | none; `incomplete` when the other side has a value | `missing` |
| text, lexical mode | the larger of the edit similarity and the trigram similarity | `edit_distance` or `trigrams` |
| text, semantic mode | the cosine of the two embeddings, clamped to `[0, 1]`; none without both embeddings | `semantic` |
| text, hybrid mode | as lexical mode; hybrid fields are not embedded until a combination is validated | `edit_distance` or `trigrams` |
| text, any mode, one side the acronym of the other's words | at least 0.9: the larger of 0.9 and the mode's similarity | `acronym` when 0.9 is larger |
| text, any mode, names with distinct words | 0.8 × the mode's similarity, with a contradiction (never a veto) | the mode's signal |
| exact, scalar or list | 1 when equal after normalization, 0 otherwise, with a contradiction | `exact` |
| exact, object | equal leaves / leaves present on both sides, compared key by key at every depth; a differing leaf is a contradiction, a key on one side only makes the field `incomplete` | `keys` |

A contradiction on a field declared discriminant (`conflict = "reject"`) is a **veto**: the pair must not match, whatever its score.

Objects are compared key by key, recursively: nested objects present on both sides are descended into, and any other value is a leaf compared by typed equality (a list is a leaf). A null value is unknown at every depth, like an absent key: it never contradicts, it only makes the field incomplete. A key present on one side only counts once, whatever its value. Two empty objects are equal values, but objects whose values are all null give no evidence: `{"port": null}` against `{"tls": null}` has no score and a coverage of 0.

## Lexical signals

Both work on the normalized text: NFC, case folded unless the field disables it.

- **Edit similarity**: `1 - levenshtein(a, b) / max(len a, len b)`, over characters.
  - It is computed only when both strings have at most 64 characters, by the bit-parallel algorithm of Myers (in Hyyrö's formulation for the global distance), which keeps a column of the dynamic-programming matrix in one machine word.
  - It catches typos in short strings, where trigrams are least informative.
- **Trigram similarity**: Jaccard index of the sets of character trigrams of the text padded with two spaces at each end.

`lexical_similarity` is this rule, shared with the lexical index ([lexical candidates](../design/lexical-search.md)), so that candidates and scores never disagree.
  - Trigrams are extracted once, when a record is prepared, and kept sorted, so a comparison is a linear merge.
  - Only lexical and hybrid text fields keep them, which is why the text mode belongs to the schema's preparation fingerprint.

## Acronym signal

A text is the acronym of another when it is one word of 5 to 10 letters or digits, once dots, hyphens, ampersands and apostrophes are removed, and it equals the initials of the other text's words, lowercased. The initials are taken of every word, or of every word except a short list of articles, prepositions and conjunctions ("of", "the", "and", "de", "für", …). "N.I.O.S.H." is the acronym of "National Institute for Occupational Safety and Health".

- **Similarity 0.9, below an exact match.** An acronym is strong evidence, not identity: on the ROR benchmark, acronyms of five letters or more matched another organization's name in none of the validation's hard negatives, but four letters did in 7% of cases and three in about half.
- **Shorter acronyms give no evidence.** "IOR" or "BLM" name too many organizations; a partition or another field must decide.
- **Names, not descriptions.** A text with 20 spaces or more has no initials.
- **Cost.** The acronym and the initials are hashed once, when the record is prepared, and when a snapshot is loaded. A comparison first compares these hashes, then confirms on the texts.

The rule applies to lexical, hybrid and semantic fields alike, and the [acronym lane](../design/search.md) finds these pairs whatever their lexical or semantic similarity.

## Distinct words

Two names built on one template, each with a word of its own, such as "National Institute of Epidemiology" and "National Institute of Oncology", get a high lexical or semantic similarity, yet name different organizations. They have **distinct words** when:
- **they share a content word**: a word other than the articles, prepositions and conjunctions of the acronym rule;
- **each has a content word of its own**: one related to no content word of the other.

Two words are related when they are equal, when one begins the other and has 3 characters or more ("univ" and "university"), or when their edit similarity is 0.8 or more ("universitat" and "universität").

- **Effect.** The field similarity is multiplied by 0.8, and the field reports a contradiction, which a text field never turns into a veto. When acronym evidence wins, there is no contradiction.
- **Not for one-sided words.** "Instituto Federal Goiano" against "Instituto Federal de Educação, Ciência e Tecnologia Goiano" is not penalized: only one side has words of its own.
- **Names, not descriptions.** As for acronyms, a text with 20 spaces or more never has distinct words, nor does a text with more than 16 content words, whatever separates them.
- **Cost.** A 64-bit summary of each text's content words is computed when the record is prepared and when a snapshot is loaded. A comparison looks at the words only when the two summaries share a bit.

The rule lowers similarities and never raises one, so candidate search stays complete.

## Semantic signal

A semantic field compares the unit embeddings of its two normalized texts, from the model chosen for the index ([models](../design/models.md)). The similarity is their cosine clamped to `[0, 1]`: opposite and unrelated texts are equally dissimilar. A text without any token the model knows has no embedding, and the field then gives no evidence rather than a made-up similarity.

Hybrid fields are scored lexically. On the critical corpus, adding their cosine to the score, as the larger or the mean of both signals, lowered the ranking quality.

## Score and coverage

Each field also has an **evidence** fraction `e` in `[0, 1]`:
- 1 for a compared scalar, list or text;
- for an object, the shared leaves over the shared leaves plus the one-sided keys;
- 0 without similarity.

Over the fields `O` that give a similarity, with weights `w`:

```text
score    = Σ_{j ∈ O} w_j e_j s_j / Σ_{j ∈ O} w_j e_j
coverage = Σ_{j ∈ O} w_j e_j / Σ_j w_j
```

When no field gives evidence the score is absent, never 1. Coverage tells how much of the schema supported the score, so a 100 % coverage never hides missing information. It is lowered by a semantic field without embeddings, by a missing value, and by object keys on one side only: `{"port": 5432}` against `{"port": 5432, "tls": true}` scores 1 with a coverage of 0.5.

## Learned weights

The score is a mean: every field counts the same whatever its values, and a difference only lowers it a little. With `min_probability`, `find`, `search` and `check_or_add` instead weigh each field's similarity by what it says in these records, as probabilistic record linkage does ([Fellegi and Sunter, 1969](https://doi.org/10.1080/01621459.1969.10501049)). Nothing is labelled: the weights come from the records of the report, or from those the index held at the last [`fit`](#weights-kept-with-an-index).

- **Levels.** Two values are `equal` when they are the same value, `close` at a similarity of at least 0.88, `partial` at 0.7 or more, and `different` below. Two objects whose shared keys agree, or two texts a model cannot tell apart, are close, not equal: a pair then weighs the same whichever record comes first. A field without evidence adds nothing, as in the score.
- **Chance, `u`.** How often a level occurs between two different entities: counted over a million pairs of one partition taken at random, every pair when there are fewer.
- **Common values.** For equal values, the share of the other records holding that value replaces `u`: sharing a rare surname weighs more than sharing a common one.
- **Inside an entity, `m`.** How often a level occurs between two records of one entity. The candidates of at most 1,024 records, at most 1,024 each, are counted by combination of levels, whatever their number, and split in two classes by expectation maximisation: the class that agrees gives `m`. Above these limits the records and their candidates are drawn with a fixed seed, each with the same chance: the same records give the same weights, and the order they are stored in does not choose which pairs are learned from.
- **Bits.** A level of a field adds `log2(m / u)` bits to a pair: positive when it is more common inside an entity than by chance. A level seen fewer than five times in the agreeing class takes the bits of the level below it.
- **Probability.** The weight of a pair is the sum of its fields' bits. With the prior, the bits against two records taken at random being one entity, it gives the probability `1 / (1 + 2^-(weight + prior))`.

**What it assumes.** Fields are taken as independent given that two records are, or are not, one entity. Two fields that always agree together, such as a name and a full name, are counted twice: compare one of them. The probability is the model's own, not a guarantee. Against labels on the 50,000 persons of the [record benchmark](../benchmarks.md#record-datasets), pairs given 0.9 to 0.99 are true 96.0 times in 100, and pairs given 0.5 to 0.9, 0.73 on average, are true 79 times in 100.

**Candidates.** A pair is weighed when a field is at least `partial`, or an exact value is equal, whatever its score. Common values and loose likenesses propose most pairs, so each record leaves some out: the partial likenesses of some fields, and its most common values, as long as everything left out, with what different fields can add, weighs less than a pair needs to reach `min_probability`. A pair that reaches it then agrees on something that is still read: none is lost, which a test checks against reading everything.

**Hard rules stay.** Partitions and vetoes apply before any weight: a vetoed pair is never returned.

### Weights kept with an index

`find` learns weights for one report and forgets them. `Finder.fit()` learns them the same way from the records the index holds, and keeps them: `search` and `check_or_add` then take `min_probability`, and `save` writes them. A decision then has two parts:

- **Frozen: `m`, `u` and the prior.** They stay as learned until the next `fit`, whatever is added, replaced or removed. Nothing learns them again on its own.
- **Live: how common a value is.** It is counted over the records the index holds at the time of the search, as `find` counts it over its records. Counts frozen with the weights would move the bits of a pair far more than frozen weights do ([measurements](../../benchmarks/spikes/weights-stability/results.md)).

**The same pair, the same bits.** With the same weights and the same records, `search` gives a pair the bits, the weight and the probability `find` gives it, to the last bit of the numbers, from either of its two records. Tests compare them on every pair of a dataset, at several minimum probabilities, with embeddings and after changes to the index. Each search leaves out lanes by the rule above, applied to the record searched for, so none of its matches is lost either: a test checks it against weighing every record of the partition.

This holds under four conditions:

- **The record is stored under its ID, or not stored.** A record that is not in the index is weighed as if it were: it counts among the holders of its values, so adding it changes none of its pairs. A record with the ID of a stored one is weighed in its place, as after an `upsert`. Without an `id_field`, a record searched for has no ID: a copy of a stored record is one record more, finds the stored one, and counts its values once more than `find` over the stored records does.
- **No work limit is reached.** With `max_entries`, the two directions of a pair read different entries: `search` can miss a pair `find` returns, and the reverse. `candidate_truncated` says so.
- **Retrieval is exact.** With `retrieval="hnsw"`, either can miss a pair, and the report says `approximate`.
- **The weights are the same.** `fit` learns what `find` learns from the same records in the same order. On more than 1,024 records, another order draws another sample. `find(exhaustive=True)` learns from every record of a partition, where `fit` reads at most 4,096 entries of each candidate lane. A fit learned before the index changed is, on purpose, not what `find` would learn now.

**When to fit again.** `m` and `u` hold when the index grows. The prior does not when it grows with entities it never held: with twice as many, two records taken at random are one entity half as often, one bit less, and probabilities are then too high. On the validation half of the 50,000 persons of the record benchmark, pairs given 0.96 by weights learned from half of the entities are true 91.3 times in 100, against 95.3 after a fit on all. A report warns when the index holds more than twice, or less than half, the records of the fit; it still decides by the weights as learned. `stats()` gives both counts. Weights learned from a few hundred records are the least stable: fit again as the index fills.

**What they depend on.** `WEIGHTS_VERSION`, now 1, covers how levels are read, how weights are learned and how they give bits. Any change in these increments it, and a snapshot whose weights come from another version, scoring version, schema or model is refused ([snapshots](../design/snapshots.md#learned-weights)).

## Explanations

The comparison lists, for each field in schema order, its similarity, its signal, whether it contradicts, whether the contradiction vetoes, and whether evidence is one-sided. Exact matches additionally report the normalization steps they needed (see [duplicate definitions](duplicate-definitions.md)).

## Validation

- `crates/univo-core/tests/comparison_corpus.rs`:
  - every pair of the critical corpus respects the hard rules: no comparison across partitions; a veto exactly when a discriminant field contradicts; `compatible` pairs incomplete and not vetoed; `exact` pairs scored 1;
  - the score is symmetric and deterministic;
  - its AUC on the corpus (0.763 at first, 0.795 with distinct words) is guarded against regressions.
- `crates/univo-engine/tests/semantic_corpus.rs`: with the default model's embeddings, the AUC is 0.776 at first and 0.827 with distinct words, guarded at 0.756; it runs when the model's files are available, as in CI.
- `crates/univo-core/tests/semantic_comparison.rs`: cosine and clamping, no evidence without both embeddings, lexical and hybrid fields unaffected by embeddings.
- `crates/univo-core/tests/object_comparison.rs`: nested nulls are unknown, nested differences veto, one-sided keys lower the coverage, objects of unknown values give no evidence, empty objects are equal.
- `crates/univo-core/tests/lexical_properties.rs`: edit similarity and trigram Jaccard against naive reference implementations.
- `crates/univo-core/src/acronym.rs`: acronyms and initials, skipped words, case and accents, the 20-space limit, and prepared hashes that select exactly the pairs the text rule accepts.
- Release budgets: one million comparisons of standard records in 550 ms (311 ms measured at first, 333 ms with acronym evidence) and of configurations with nested parameters in 250 ms (143 ms, then 158 ms).


Search preserves verified whole-record equality when the pairwise score is absent because semantic tokens have no embedding. This is engine `SEARCH_VERSION=1`, independent of the scoring version (`SCORING_VERSION=4`); it assigns exact evidence only after the complete equality oracle succeeds, and does not turn partial unknown-token equality into semantic evidence.
