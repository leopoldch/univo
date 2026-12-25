# Telling generic words from identifying ones

2026-12-21, base `e315368`, Linux x86-64, for [issue #57](https://github.com/leopoldch/univo/issues/57). **A Python prototype over Univo's own candidates and signals. It changes nothing in Univo; production scoring remains version 4.**

## Question

Names with distinct words get a fixed factor of 0.8 ([scoring](../../../docs/reference/scoring.md#distinct-words)), whether the words that differ are "Group" and "Holding" or "Lyon" and "Paris". Would a small learned score that combines spelling, cosine, acronyms and word rarity rank pairs better, and does the gain hold on a corpus it was not learned on?

**Answer.** No learned score passes: each one that gains on the corpus it learned from loses on another. The most promising rule reads no rarity: a factor for names that hold different **numbers**. By score it takes `abt_buy` from 0.546 to 0.687 on test and barely moves anything else. It stays a proposal, because it loses a little on `historical_50k` and in decisions by probability ([details](#proposal-distinct-numbers)).

## Protocol

[candidates.py](candidates.py) writes Univo's candidates with their scores and field similarities; [word_rarity.py](word_rarity.py) replaces the similarity of each text field and measures again, on the same candidates.

- **Two families of signals** ([signals.py](signals.py)), kept apart because they cost the product differently:
  - corpus-independent: Univo's own (the mode's similarity, spelling, acronym, distinct words), word alignment, conflict and agreement of numbers, conflict and agreement of references such as `rtx4090`;
  - corpus-dependent: word rarity, from document frequencies over the texts of the split.
- **Port checked.** Today's rule, recomputed in Python, agrees with the engine on all 6,190,946 field similarities compared.
- **Learned scores.** A logistic regression over 3 to 14 signals, one per mode, ridge 1, learned on the train split of the ROR pairs, on the validation half of `abt_buy`, or on both.
- **Corpora**, each with its published protocol: the five [record datasets](../../records/README.md), the ROR pairs of the [quality gate](../../../docs/benchmarks.md#name-quality), the ROR names deduplicated against their entities, and the [critical corpus](../../../docs/development/critical-corpus.md).
- **Thresholds, schemas and rules come from validation.** The rules and their factors were fixed on a run that left the test splits unread. The test splits were then measured, and nothing was chosen from them. The measurement was repeated once after removing unused code, with the same figures.

## Results

F1 on pairs for the record datasets, F1 on removed records for the ROR names, recall at 98% precision on validation for the ROR gate, AUC for the critical corpus, which has no split. The ROR and critical columns are given for the semantic mode. Each cell is **validation / test**.

### Fixed rules

| Rule | `abt_buy` | `dblp_acm` | `historical_50k` | ROR gate | ROR names | Critical AUC |
| --- | --- | --- | --- | --- | --- | --- |
| Today | 0.573 / 0.546 | 0.973 / 0.980 | 0.797 / 0.791 | 43.0% / 40.8% | 0.474 / 0.424 | 0.827 |
| No distinct-words rule | 0.622 / 0.572 | 0.975 / 0.983 | 0.793 / 0.782 | 36.4% / 35.2% | 0.450 / 0.398 | 0.778 |
| **Numbers**, 0.8, names only | 0.746 / 0.687 | 0.973 / 0.980 | 0.797 / 0.791 | 43.0% / 40.8% | 0.474 / 0.425 | 0.842 |
| Numbers, 0.6 | 0.769 / 0.719 | 0.973 / 0.980 | 0.797 / 0.791 | 43.0% / 40.8% | 0.474 / 0.425 | 0.855 |
| Numbers, 0.8, any text | 0.746 / 0.687 | 0.973 / 0.980 | 0.790 / 0.766 | 43.0% / 40.8% | 0.474 / 0.425 | 0.842 |
| Numbers, and no distinct words when a reference is shared | 0.801 / 0.771 | 0.973 / 0.980 | 0.797 / 0.790 | 43.0% / 40.8% | 0.474 / 0.425 | 0.842 |
| Rarity: 0.8 only when the differing words are rare | 0.587 / 0.561 | 0.973 / 0.979 | 0.796 / 0.791 | 43.6% / 41.0% | 0.476 / 0.428 | 0.827 |
| Rarity: factor from 1 to 0.6 by rarity | 0.478 / 0.478 | 0.972 / 0.975 | 0.791 / 0.786 | 44.3% / 41.5% | 0.459 / 0.422 | 0.836 |

The Febrl datasets move by at most 0.0012 under every fixed rule. Two rules move the entities F1 of `historical_50k` (today 0.679 / 0.581): numbers in any text, 0.707 / 0.646, and shared references, 0.674 / 0.666.

### Learned scores, on a corpus they did not learn from

This is what a default would do for a user.

| Learned on | Signals | `abt_buy` | `dblp_acm` | `historical_50k` | ROR gate | ROR names | Critical AUC |
| --- | --- | --- | --- | --- | --- | --- | --- |
| | Today | 0.573 / 0.546 | 0.973 / 0.980 | 0.797 / 0.791 | 43.0% / 40.8% | 0.474 / 0.424 | 0.827 |
| ROR | Univo's own | 0.447 / 0.415 | 0.969 / 0.973 | 0.763 / 0.755 | in-domain | in-domain | 0.843 |
| ROR | independent | 0.593 / 0.598 | 0.949 / 0.951 | 0.779 / 0.754 | in-domain | in-domain | 0.764 |
| ROR | with rarity | 0.648 / 0.642 | 0.959 / 0.964 | 0.782 / 0.757 | in-domain | in-domain | 0.759 |
| `abt_buy` | Univo's own | in-domain | 0.979 / 0.982 | 0.740 / 0.714 | 23.1% / 22.3% | 0.391 / 0.332 | 0.768 |
| `abt_buy` | independent | in-domain | 0.976 / 0.987 | 0.771 / 0.748 | 18.2% / 18.3% | 0.377 / 0.332 | 0.818 |
| `abt_buy` | with rarity | in-domain | 0.973 / 0.978 | 0.820 / 0.812 | 16.1% / 16.3% | 0.393 / 0.356 | 0.776 |

### Learned scores, on the corpus they learned from

**An upper bound for labelled data.** These figures use labels of the same corpus, and do not compare with the label-free figures above or in the published benchmarks. On `abt_buy` validation is also the half the score learned from: only the test figure means something.

| Signals | `abt_buy` | ROR gate | ROR names | ROR pairs, AUC |
| --- | --- | --- | --- | --- |
| Today, not learned | 0.573 / 0.546 | 43.0% / 40.8% | 0.474 / 0.424 | 0.740 / 0.730 |
| Univo's own | 0.636 / 0.583 | 43.8% / 42.1% | 0.376 / 0.346 | 0.790 / 0.769 |
| independent | 0.850 / 0.821 | 41.2% / 40.0% | 0.427 / 0.394 | 0.819 / 0.800 |
| with rarity | 0.860 / 0.819 | 43.9% / 42.5% | 0.425 / 0.399 | 0.830 / 0.810 |

Learned on both corpora together, the independent score reaches 0.821 / 0.784 on `abt_buy`, but drops the ROR gate to 40.5% / 39.3%, `dblp_acm` to 0.950 / 0.951 and the critical AUC to 0.770.

## Reading

- **A learned score does not transfer.** ROR teaches that long shared spelling is suspect, since its hard negatives share a template, and gives spelling a negative weight. Products teach the opposite, and publications lose with it. No learned score keeps every guard.
- **Rarity is not where the gain is.** Without it, the in-domain score on `abt_buy` is as good (0.821 against 0.819). As a fixed rule, it moves the ROR gate by about one point and `abt_buy` either way.
- **Numbers are.** Trigrams, edits and cosines all see "KDL40V4100" and "KDL46V4100" as nearly equal. Among the candidates of `abt_buy` validation, by name and by meaning, names hold different numbers in 90% of the wrong pairs and 12% of the true ones.
- **The fixed 0.8 is worth keeping.** Without it the ROR gate loses 6.6 points and the critical AUC 0.05, although product names and publications would do slightly better.

## Does rarity drift?

Yes. Word rarity was counted on a random 10% or 30% of the texts of a validation split instead of all of them, five draws each, with the threshold left where the whole corpus put it. Decisions that change, on average:

| Corpus | Score with rarity | Pairs scored | Kept at the threshold | Changed at 10% | Changed at 30% |
| --- | --- | --- | --- | --- | --- |
| ROR pairs | step | 2,429 | 982 | 0 | 0 |
| | graded | 2,429 | 945 | 19 | 13 |
| | learned on ROR | 2,429 | 1,615 | 81 | 63 |
| `abt_buy` | step | 2,183 | 519 | 24 | 14 |
| | graded | 2,183 | 466 | 74 | 45 |
| | learned on ROR | 2,183 | 489 | 62 | 31 |
| | learned on `abt_buy` | 2,183 | 455 | 33 | 18 |

An index that grows from a tenth of its size to all of it would change up to 3.4% of its decisions with the records of the pair untouched, as many as 16 for 100 pairs kept. Rarity would need:

- **in the index**, the document frequency of every content word of each text field, by partition or not, updated by `add`, `upsert` and `remove`;
- **in snapshots**, the same table, or a count again from the stored texts when loading;
- **in the contract**, a score that depends on the other records: two identical calls to `search` could differ after an unrelated `add`.

The gain measured does not pay for this.

## Proposal: distinct numbers

> Two names that each hold a number the other does not score 0.8 of their similarity, and contradict. A number is a run of digits, wherever it is written, without its leading zeros. A name holds a content word without a digit, which a date, a postcode or an identifier does not.

For it:
- the gain on `abt_buy`, on validation and on test, with every schema, with no learned coefficient and no corpus statistics;
- the critical AUC, 0.795 to 0.806 without a model and 0.827 to 0.842 with it;
- it lowers similarities and never raises one, so candidate search stays complete.

Against it, and why it is not shipped here:
- **It is not strictly neutral.** On `historical_50k` validation, at 95% precision, it loses 18 of 154,050 true pairs (recall 64.18% to 64.17%), and the entities F1 of one schema that is not the best falls by 0.00003. No tolerance had been set before the run, so none is claimed after it.
- **One real corpus carries the gain**, the one the rule was designed on. The critical corpus agrees, but it is written by hand and has no held-out split. The other corpora hold few names with numbers.
- **It hits true pairs too**: 12% of those of `abt_buy` by name, 36% when descriptions are compared, where two shops quote different dimensions.
- **It costs something by probability.** `find(min_probability=...)` reads the same similarities as levels, which the prototype does not cover. Measured with the rule built into the engine:

| Pairs F1, validation / test | By score, today | By score, numbers | By probability, today | By probability, numbers |
| --- | --- | --- | --- | --- |
| `abt_buy` | 0.573 / 0.546 | 0.743 / 0.692 | 0.4561 / 0.4571 | **0.4527** / 0.4606 |
| `dblp_acm` | 0.973 / 0.980 | 0.973 / 0.980 | 0.9710 / 0.9622 | 0.9719 / 0.9617 |
| `historical_50k` | 0.797 / 0.791 | 0.797 / 0.791 | 0.8808 / 0.8790 | 0.8808 / 0.8791 |

Febrl does not lose, and both ROR gates find the same pairs, 193 and 579. These figures are in [engine.json](engine.json), and the Rust change is [distinct-numbers.patch](distinct-numbers.patch), a draft over the base commit that does not update the docs or the version checked by the Python tests. The engine and the prototype give the same scores; on `abt_buy` they differ slightly in F1 because the engine refills the ten best matches of a record.

**Left to the maintainer.** Whether these losses are acceptable for that gain; whether a second product corpus should confirm the gain first. The factor of 0.6 and the shared references do better on `abt_buy`, and lose more F1 on `historical_50k`.

## Limits

- **Candidates are fixed.** A pair Univo does not write today, below a score of 0.5, or 0.6 on `historical_50k`, or past the ten best matches when linking, is absent for every rule. Rules that give more than today, the learned ones and the shared references, are understated, and a learned score could not ship without a candidate lane of its own.
- **Numbers are read as written.** "1,000" against "1000", or "1.5 L" against "1500 ml", count as different numbers.
- **`abt_buy` validation taught the rules**: the numbers and references were designed by looking at its pairs. Only its test half is held out.
- **One language family.** Digits are ASCII, and every corpus is written mostly in Latin script.
- **Hybrid fields were not studied.** They are scored lexically, and using the cosine there would load a model by default.
- **The published figures did not move**: they are those of scoring version 4.

Every number is in [results.json](results.json). Reproduce with the data of the [record benchmark](../../records/README.md#reproduce) and the ROR pairs of the [benchmarks page](../../../docs/benchmarks.md#reproduce):

```bash
python -I benchmarks/spikes/word-rarity/candidates.py --records $DATA --ror /tmp/ror-pairs.jsonl \
  --model-path $MODEL --output /tmp/word-rarity
python -I benchmarks/spikes/word-rarity/word_rarity.py --candidates /tmp/word-rarity \
  --output benchmarks/spikes/word-rarity/results.json
```

`--validation` leaves the test splits unread.
