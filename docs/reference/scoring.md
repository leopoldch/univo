# Pairwise scoring

How two prepared records are compared, field by field, into a score, a coverage and a list of contradictions. It combines lexical signals and semantic similarity. The rules are versioned by `SCORING_VERSION`, now 4: any change in a similarity, a signal or a score increments it. Version 3 adds acronym evidence, version 4 distinct words; snapshots saved with an earlier version are refused and must be rebuilt from the records.

Scores rank pairs. **They are not probabilities**, and no threshold is defined here: thresholds are calibrated on a separate dataset ([benchmarks](../benchmarks.md#name-quality)). [Learned weights](#learned-weights) combine the same field similarities another way, into a probability learned from the records of one report.

## Comparing two records

`compare(schema, left, right)` takes two records prepared with the same schema; `compare_with_vectors` also takes the embeddings of their semantic fields, as the engine computes them (see [vector search](../design/vector-search.md)). Without embeddings, semantic fields give no evidence.

- Records of different partitions are never compared: the result is `None`.
- Records prepared with another schema are refused with `state.schema_mismatch`.

Otherwise each field yields a similarity in `[0, 1]`, or no similarity when it gives no evidence.

| Field | Similarity | Signal |
| --- | --- | --- |
| absent, null or blank on at least one side | none; `incomplete` when the other side has a value | `missing` |
| text, lexical mode | the larger of the edit similarity and the trigram similarity | `edit_distance` or `trigrams` |
| text, edit mode | the edit similarity alone, whatever the length ([edit mode](#edit-mode)) | `edit_distance` |
| text, semantic mode | the cosine of the two embeddings, clamped to `[0, 1]`; none without both embeddings | `semantic` |
| text, hybrid mode | as lexical mode; hybrid fields are not embedded until a combination is validated | `edit_distance` or `trigrams` |
| text, any mode but edit, one side the acronym of the other's words | at least 0.9: the larger of 0.9 and the mode's similarity | `acronym` when 0.9 is larger |
| text, any mode but edit, names with distinct words | 0.8 × the mode's similarity, with a contradiction (never a veto) | the mode's signal |
| exact, scalar or list | 1 when equal after normalization, 0 otherwise, with a contradiction | `exact` |
| exact, object | equal leaves / leaves present on both sides, compared key by key at every depth; a differing leaf is a contradiction, a key on one side only makes the field `incomplete` | `keys` |

A contradiction on a field declared discriminant (`conflict = "reject"`) is a **veto**: the pair must not match, whatever its score.

Objects are compared key by key, recursively: nested objects present on both sides are descended into, and any other value is a leaf compared by typed equality (a list is a leaf). A null value is unknown at every depth, like an absent key: it never contradicts, it only makes the field incomplete. A key present on one side only counts once, whatever its value. Two empty objects are equal values, but objects whose values are all null give no evidence: `{"port": null}` against `{"tls": null}` has no score and a coverage of 0.

## Lexical signals

Both work on the normalized text: NFC, case folded unless the field disables it.

- **Edit similarity**: `1 - levenshtein(a, b) / max(len a, len b)`, over characters.
  - Outside the [edit mode](#edit-mode), it is computed only when both strings have at most 64 characters, by the bit-parallel algorithm of Myers (in Hyyrö's formulation for the global distance), which keeps a column of the dynamic-programming matrix in one machine word.
  - It catches typos in short strings, where trigrams are least informative.
- **Trigram similarity**: Jaccard index of the sets of character trigrams of the text padded with two spaces at each end.

`lexical_similarity` is this rule, shared with the lexical index ([lexical candidates](../design/lexical-search.md)), so that candidates and scores never disagree.
  - Trigrams are extracted once, when a record is prepared, and kept sorted, so a comparison is a linear merge.
  - Text fields keep them in every mode but semantic, which is why the text mode belongs to the schema's preparation fingerprint.

## Edit mode

`Text(mode="edit")` scores two texts by their edit similarity, whatever their length, and by nothing else: no trigrams, no acronyms, no rule on distinct words, so never a contradiction. It is the measure of edited copies, where the other modes are made for names:

- **Long texts.** One edit changes three trigrams, so a copy with one edit in 25 characters keeps an edit similarity of 0.96 and a trigram similarity near 0.79.
- **Numbers and short words.** A typo in a word of fewer than five characters makes a word that the other name lacks (in a longer one, the two words stay 0.8 alike, and count as related): the rule on distinct words lowers the score by a fifth, on purpose, since two numbers often are two entities. The edit mode does not know numbers from words.

Above 64 characters the distance is computed on one word of 128 bits that follows the main diagonal, for at most 63 edits (`crates/univo-core/src/edits.rs`). With more, the cells that so many edits can reach take several words, and unrelated texts are left as soon as no path can stay within: the cost grows with the length times the edits allowed. Searches stop at the largest distance the minimum score allows; scoring a pair whatever its distance is only for `exhaustive=True` and for pairs that another field proposes.

The mode adds a similarity and changes none, so `SCORING_VERSION` stays 4. A version without it refuses a snapshot whose schema has it.

## Acronym signal

A text is the acronym of another when it is one word of 5 to 10 letters or digits, once dots, hyphens, ampersands and apostrophes are removed, and it equals the initials of the other text's words, lowercased. The initials are taken of every word, or of every word except a short list of articles, prepositions and conjunctions ("of", "the", "and", "de", "für", …). "N.I.O.S.H." is the acronym of "National Institute for Occupational Safety and Health".

- **Similarity 0.9, below an exact match.** An acronym is strong evidence, not identity: on the ROR benchmark, acronyms of five letters or more matched another organization's name in none of the validation's hard negatives, but four letters did in 7% of cases and three in about half.
- **Shorter acronyms give no evidence.** "IOR" or "BLM" name too many organizations; a partition or another field must decide.
- **Names, not descriptions.** A text with 20 spaces or more has no initials.
- **Cost.** The acronym and the initials are hashed once, when the record is prepared, and when a snapshot is loaded. A comparison first compares these hashes, then confirms on the texts.

The rule applies to lexical, hybrid and semantic fields alike, not to the edit mode, and the [acronym lane](../design/search.md) finds these pairs whatever their lexical or semantic similarity.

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

The score is a mean: every field counts the same whatever its values, and a difference only lowers it a little. With `min_probability`, `find` instead weighs each field's similarity by what it says in these records, as probabilistic record linkage does ([Fellegi and Sunter, 1969](https://doi.org/10.1080/01621459.1969.10501049)). Nothing is labelled: the weights come from the records of the report.

- **Levels.** Two values are `equal` when they are the same value, `close` at a similarity of at least 0.88, `partial` at 0.7 or more or when one text [holds the words of the other](#held-words), and `different` below. Two objects whose shared keys agree, or two texts a model cannot tell apart, are close, not equal: a pair then weighs the same whichever record comes first. A field without evidence adds nothing, as in the score.
- **Chance, `u`.** How often a level occurs between two different entities: counted over a million pairs of one partition taken at random, every pair when there are fewer.
- **Common values.** For equal values, the share of the other records holding that value replaces `u`: sharing a rare surname weighs more than sharing a common one.
- **Inside an entity, `m`.** How often a level occurs between two records of one entity. The candidates of at most 1,024 records, those a search of each field finds in at most 4,096 entries, are counted by combination of levels, whatever their number, and split in two classes by expectation maximisation: the class that agrees gives `m`. That class starts as one candidate in a thousand, so that a common value, which proposes thousands of unrelated pairs in a large index, is not taken for it. With one field, or one combination of levels, nothing tells two classes apart, and it starts at three in ten. When the class found agrees on hardly more than one field (fewer than 1.25 on average), the two classes tell a common value from the rest, not entities: a table with one of seven cities in each record does that. The classes are then sought again with the other one held at `u`, beside every pair the candidates were drawn from. If that finds no more, the first weights are kept and the report warns. Above 1,024 records those learned from are drawn with a fixed seed, each with the same chance: the same records give the same weights, and the order they are stored in does not choose which pairs are learned from.
- **Bits.** A level of a field adds `log2(m / u)` bits to a pair: positive when it is more common inside an entity than by chance. A level seen fewer than five times in the agreeing class takes the bits of the level below it.
- **Probability.** The weight of a pair is the sum of its fields' bits. With the prior, the bits against two records taken at random being one entity, it gives the probability `1 / (1 + 2^-(weight + prior))`.

**Two sources.** `link` counts chance over pairs across the sources, learns from the candidates that the records of the smaller source have in the other, and its prior is that of such a pair. How common a value is counts both sources together.

**Labels.** Pairs known to be one entity or not can correct the bits of each level and the prior ([labels](../design/labels.md)). Without labels, nothing is corrected.

**What it assumes.** Fields are taken as independent given that two records are, or are not, one entity. Two fields that always agree together, such as a name and a full name, are counted twice: compare one of them. An email made from the name and compared as text counts it twice too: compare it with `Exact()`. The probability is the model's own, not a guarantee. Against labels on the 50,000 persons of the [record benchmark](../benchmarks.md#record-datasets), pairs given 0.9 to 0.99 are true 96.0 times in 100, and pairs given 0.5 to 0.9, 0.73 on average, are true 79 times in 100.

**Candidates.** A pair is weighed when a field is at least `partial`, or an exact value is equal, whatever its score. Common values and loose likenesses propose most pairs, so each record leaves some out, at the least expected cost ([pairs by value](../design/search.md#pairs-by-value)), as long as everything left out, with what different fields can add, weighs less than a pair needs to reach `min_probability`. A pair that reaches it then agrees on something that is still read: none is lost, which a test checks against reading everything. The exception is a `min_probability` so low that a pair which agrees on nothing reaches it: a few percent usually, one half or more when the fields say little. The report then has a warning, and only `exhaustive=True` returns those pairs.

**Hard rules stay.** Partitions and vetoes apply before any weight: a vetoed pair is never returned.

### Held words

One source writes "3393 Peachtree Rd.", another "3393 Peachtree Rd., Lenox Square Mall"; one "Four Seasons", another "Four Seasons Grill Room". Most of the longer text is missing from the shorter one, so their similarity is low, and the score reads it as it is. Learned weights can do better, because they measure how often this happens between two entities by chance, and between two records of one: such a pair of texts is at least `partial`.

- **The rule.** The words of one text, its runs of letters and digits, follow each other in the same order among those of the other, which has more words. The shorter one has 3 letters or digits at least, and a word other than an article, a preposition or a conjunction. The longer one has at most 16 words.
- **Where.** Lexical and hybrid texts. The edit mode counts edits and nothing else, and a semantic field has its cosine.
- **What does not change.** No similarity, score, signal nor `min_score` report: `SCORING_VERSION` stays 4. `field_scores` still shows the low similarity, and `field_weights` the bits of a partial likeness.
- **Not for common texts.** The words count only when at most 20 records of the partition hold them, as their whole text or in a longer one. One more record can therefore take such a likeness away. Two persons who are both "Mary", one "Mary Barrie", share a common first name and nothing more: such a pair stays `different`. "New York" and "New York City" stay so too, where many records name either.
- **Only where the other fields confirm it.** "Acme Holdings" may be another company than "Acme", and the text does not tell. The weights are first learned as if such texts were different. The rule stays in a field only if these weights, without that field, give its pairs a probability of 0.1 or more on average, over the records learned from. Company names with nothing but a city never pass; with a phone or a street that copies share, they do, and that field then weighs against a subsidiary. Elsewhere, the report is the one without the rule.
- **It depends on the other records,** as the weight of an equal value does.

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
- `crates/univo-core/tests/lexical_properties.rs`: edit similarity and trigram Jaccard against naive reference implementations; for the edit mode, texts of up to 300 characters and up to 90 edits, with every limit around their distance.
- `crates/univo-core/src/within.rs`: held words, whole words only and in order, and the hashes that find exactly the pairs the text rule accepts.
- `crates/univo-engine/src/weighted/held.rs`: subsidiaries are not matched with their company, with or without a phone; longer names are, when a phone confirms them; the partitions of a table do not change each other's matches.
- `crates/univo-core/src/acronym.rs`: acronyms and initials, skipped words, case and accents, the 20-space limit, and prepared hashes that select exactly the pairs the text rule accepts.
- Release budgets: one million comparisons of standard records in 550 ms (311 ms measured at first, 333 ms with acronym evidence) and of configurations with nested parameters in 250 ms (143 ms, then 158 ms).


Search preserves verified whole-record equality when the pairwise score is absent because semantic tokens have no embedding. This is engine `SEARCH_VERSION=1`, independent of the scoring version (`SCORING_VERSION=4`); it assigns exact evidence only after the complete equality oracle succeeds, and does not turn partial unknown-token equality into semantic evidence.
