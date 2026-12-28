# Benchmarks

Univo against [SemHash](https://github.com/MinishLab/semhash) 0.5.0, the closest existing tool: local deduplication with the same family of static models. Both tools run offline with the same model files. Raw results and scripts are in [benchmarks/](../benchmarks).

**Machine.** Apple M2 (4 performance and 4 efficiency cores), 16 GiB, macOS 27.0, CPython 3.14.7 for Univo and 3.12.14 for SemHash, release wheels installed outside the source tree. Timings are from the code of Univo 1.0.2, on mains power, with each tool run in alternation (A B B A).

**SemHash 0.6.1.** It is faster than 0.5.0, and nothing on this page has been measured again with it. On a Ryzen 7 5800X3D (16 threads, Linux), it deduplicates the 100,000 names below in 4.0 s, against 6.3 s for the PyPI wheel of Univo 1.0.2 and 0.52 s for Univo 1.1.0 ([larger sizes](#larger-sizes-on-linux)).

## Speed

[scale.py](../benchmarks/comparison/scale.py) deduplicates synthetic company names in one partition. One record in ten repeats an earlier name with a typo. Each tool runs at its default threshold, on every core, and turns pairs into removals with SemHash's rule inside the timed section. Wall time includes importing the tool and loading the model.

| Records | Univo 1.0.2, semantic | Univo 1.0.1 | SemHash |
| --- | --- | --- | --- |
| 10,000 | **0.09 s**, 66 MiB | 0.19 s, 155 MiB | 1.01–1.03 s, 156 MiB |
| 30,000 | **0.45–0.48 s**, 101 MiB | 0.61–0.63 s, 183 MiB | 2.04–2.15 s, 227 MiB |
| 100,000 | **4.4–4.6 s**, 197 MiB | 4.9–5.0 s, 263 MiB | 7.8–8.3 s, 489 MiB |

- **Exact against approximate.** Univo's search is exhaustive and returns every pair above the threshold. SemHash uses an approximate usearch index.
- **Different thresholds.** They remove different numbers of records (6,305 and 4,122 at 100,000), so this compares cost, not quality.
- **What 1.0.2 changes.** Univo runs the default model's tokenizer itself and keeps its int8 table as stored, with the same vectors and results. The model loads and is verified in 9–12 ms instead of 75–94 ms, adds 20 MiB instead of 111 MiB, and encodes one name in 0.92 µs instead of 7.3 µs on one thread. At 100,000 names the all-pairs scan dominates, so the total moves less.
- **Raw results.** [scale-1.0.2.jsonl](../benchmarks/comparison/results/scale-1.0.2.jsonl), two runs of each at each size; the 1.0.1 column is `main` just before 1.0.2's encoder (e70e202), whose all-pairs search is that of 1.0.1. Model cost: [native-embedder-macos-arm64.jsonl](../benchmarks/performance/native-embedder-macos-arm64.jsonl) with [python_model.py](../benchmarks/performance/python_model.py). Earlier: [scale-1.0.1.jsonl](../benchmarks/comparison/results/scale-1.0.1.jsonl), with the 1.0.1 wheel from PyPI. Every change and its measurement is in [performance](development/performance.md).

Univo also deduplicates lexically, with no model: 100,000 names take **2.0–2.6 s** for synthetic names (same runs) and **2.2 s** for real ROR names. SemHash has no lexical mode.

## One record at a time

[check_or_add.py](../benchmarks/comparison/check_or_add.py) adds 100,000 of the same synthetic names to one partition, then checks 500 new ones with `check_or_add` at the default threshold of 0.8, timing each call. The model is loaded while adding, so the checks do not include it. Univo 1.0.2 code, Python 3.14, one thread, on mains power; two runs.

| Name field | Add 100,000 | Check one, median | Check one, p95 |
| --- | --- | --- | --- |
| Lexical | 0.15 s | 0.16 ms | 0.38–0.39 ms |
| Semantic, default model | 0.19 s | 0.51 ms | 0.55–0.56 ms |

In 1.0.1, a semantic check took 1.31–1.33 ms and adding the 100,000 names 0.49 s. 1.0.2 skips the vectors that cannot reach the threshold ([#58](https://github.com/leopoldch/univo/pull/58)) and encodes faster.

A semantic check scans every vector of the partition, so it grows with the partition. A lexical check grows with the number of candidates that share trigrams with the new record.

## Name quality

**Corpus.** ROR name aliases, protocol `ror-alias-v2` ([manifest](../benchmarks/quality/ror-alias-v2/corpus.json)), built from the [ROR v2.14](https://zenodo.org/records/23187250) dump under CC0.
- **Entities.** 4,000 active organizations with aliases, chosen by hash, split by ROR ID into train (60%, unused), validation (20%) and test (20%).
- **Positives.** A display name and up to three of its aliases, labels or acronyms.
- **Negatives.** Neighbouring display names, a name halfway through the list, and organizations that ROR lists with the same acronym, all within the split.

**Against SemHash.** Each split's distinct names form one dataset of about 2,100 records; records sharing a ROR ID are duplicates. Both tools use the default model and SemHash's own decision rule ([dedupe.py](../benchmarks/comparison/dedupe.py)). The threshold of best F1 is chosen on validation, then applied once to test.

| Tool | Threshold | Test precision | Test recall |
| --- | --- | --- | --- |
| Univo, exact normalized | 1.00 | 6.7% | 0.1% |
| Univo, lexical | 0.51 | 40.3% | 19.3% |
| **Univo, semantic** | 0.63 | **62.5%** | **32.1%** |
| SemHash | 0.63 | 48.0% | 30.1% |

- **Same model, better decisions.** Univo adds acronym evidence and scores names on one template with distinct words lower, such as "Institute of Epidemiology" and "Institute of Oncology".
- **Equal names are not proof.** Most exact copies belong to different organizations.
- **No tool reaches 98% precision** on validation, so the high-precision rule abstains for all of them.

Raw results: [Univo](../benchmarks/comparison/results/ror-univo-semantic.json) ([lexical](../benchmarks/comparison/results/ror-univo-lexical.json), [exact](../benchmarks/comparison/results/ror-univo-exact.json)), [SemHash](../benchmarks/comparison/results/ror-semhash.json), with full curves.

**Calibration.** [evaluate_quality.py](../tools/quality/evaluate_quality.py) scores every pair with an exhaustive search. The threshold is the highest recall at precision ≥ 98% on validation, with at least 20 true positives; the test split is never used to choose it.

| Comparator | Validation threshold | Test precision | Test recall | Test AUC |
| --- | --- | --- | --- | --- |
| [Lexical](../benchmarks/quality/ror-alias-v2/lexical.json) | 0.590 | 95.6% | 14.5% | 0.461 |
| [Default model](../benchmarks/quality/ror-alias-v2/default-model.json) | 0.557 | 96.0% | 40.8% | 0.730 |

- **Precision without full recall.** Both stay near 96% precision, below the 98% precision and 90% recall targets set for automatic decisions. Version 1.0 therefore promises complete search and explained scores, not automatic decisions.
- **History.** Earlier scoring versions and models are in the same folders.

## Structured records

The [critical corpus](development/critical-corpus.md) has 222 valid pairs: organizations partitioned by tenant, products with a discriminant SKU, and configurations whose environment and parameters must agree. 44 pairs must never match: 32 contradict a discriminant field, such as `prod` against `staging`, and 12 belong to different tenants.

Univo is given schemas with partitions and vetoes. SemHash is given the same fields as columns, which it embeds together. [critical.py](../benchmarks/comparison/critical.py) reports each tool at its default threshold.

| Tool | Forbidden matches (of 44) | Duplicates found (of 93) | Distinct pairs matched (of 85) | AUC |
| --- | --- | --- | --- | --- |
| Univo, lexical, 0.8 | **0** | 56 | **9** | 0.815 |
| Univo, semantic, 0.8 | **0** | **64** | **9** | **0.833** |
| SemHash, 0.9 | 35 | 46 | 16 | 0.714 |

- **Hard rules.** Univo matches none of the 44 forbidden pairs at any threshold from 0.50 to 1.00. SemHash still matches 6 at 0.99: records that differ only by `prod` and `staging` have nearly equal embeddings.
- **Fairness.** SemHash does not claim to handle partitions or discriminant fields. A SemHash user would split records by tenant and filter vetoes in their own code.

Raw results: [Univo lexical](../benchmarks/comparison/results/critical-univo-lexical.json), [Univo semantic](../benchmarks/comparison/results/critical-univo-semantic.json), [SemHash](../benchmarks/comparison/results/critical-semhash.json).

## Footprint

| | Univo | SemHash |
| --- | --- | --- |
| Install, macOS arm64 | one 2.4 MiB wheel, 5.1 MiB installed, no Python dependency (Linux x86-64: 2.6 and 6.1 MiB) | 30 packages, 64 MiB installed |
| Model | 14.6 MiB, pinned revision and checksums, strict offline mode | downloaded at first use; offline needs a local path |
| Records | typed fields, IDs, partitions, vetoes, missing values | text columns |
| Index | add, upsert, remove, snapshots, `check_or_add` | built once for a dataset, then queried; no add, update or remove |

## Record datasets

Five public datasets of records with several fields and known duplicates, with [Splink](https://github.com/moj-analytical-services/splink) 5.0.0 run with the settings of its own examples where it publishes some. Schemas and thresholds are chosen on one half of each dataset and measured once on the other. F1 on pairs, then on the entities the pairs form once closed transitively:

| Dataset | Univo, by score | Univo, by probability | Splink |
| --- | --- | --- | --- |
| Febrl 3, 5,000 synthetic persons | 0.998, entities 0.999 | **1.000**, entities **1.000** | 0.995, entities 0.998 |
| Febrl 4, linking 5,000 persons | 0.999 | **1.000** | 0.999 |
| 50,000 historical persons with errors | 0.791, entities 0.581 | **0.878**, entities **0.922** | 0.773, entities 0.840 |
| DBLP and ACM publications, linking | **0.980** | 0.962 | no published settings |
| Abt and Buy products, linking | **0.546** | 0.457 | no published settings |

By score gives the pairs of 1.0.2; by probability is `find(min_probability=...)`, with weights learned from the records without labels ([learned weights](reference/scoring.md#learned-weights)).

- **Clean records.** Every tool finds nearly every pair.
- **Many noisy records per person.** By score, wrong pairs score high enough to join entities; `group`, which does not chain pairs, reaches 0.713 at 94% precision. By probability, Univo passes Splink on pairs and on entities, in 4.8 s against 16.6 s by score and 3.7 s for Splink, timed once on an Apple M2 with the first version of the weights. At commit 4261527 on a Ryzen 7 5800X3D: 2.7 s against 4.2 s for Splink, medians of three runs on the test half ([results](../benchmarks/records/results-linux-x86_64.json)).
- **Groups by probability.** `group(min_probability=...)`, new in 1.1.0, groups those persons without closing every pair: entities 0.947, in 0.63 s. GoldenMatch 3.28.0, at its best setting on validation, reaches 0.840 in 5.5 s ([protocol](../benchmarks/records/README.md#results)).
- **Without any setting.** `suggest_schema` then `group(min_probability=0.9)`, new in 1.1.0, against the two automatic modes of GoldenMatch 3.28.0, each tool given the whole table: 0.911, 0.855 and 0.940 on `chicago`, `restaurants` and `historical_50k`, where the better of its modes reaches 0.875, 0.642 and 0.840 ([every dataset](../benchmarks/records/README.md#results)).
- **Answers from a person.** With `labels`, new in 1.1.0, against Dedupe 3.0.3 for the same number of answers: ahead on average on Chicago's sites (F1 of the groups after 20: 0.930 against 0.889, medians of 0.933 and 0.911; after 40, the median of Dedupe is ahead by 0.3 points), and behind on restaurants of two guides from 20 answers on (0.848 against 0.916) ([protocol](../benchmarks/records/README.md#answers-from-a-person)).
- **Probabilities.** Above 0.9, the probability given is the share of true pairs on that dataset: 0.961 given, 0.960 true.
- **Easy linking and free text.** A well chosen schema by score still does better on publications, and on product descriptions weights have nothing to weigh.

Method, every number and the limits of the comparison: [benchmarks/records](../benchmarks/records/README.md).

## Larger sizes, on Linux

Univo 1.1.0, with its [edit mode](reference/scoring.md#edit-mode), against the latest version of each tool on 2026-12-27: SemHash 0.6.1, string-grouper 0.8.0, Rensa 0.6.0, RapidFuzz 4.0.1, GoldenMatch 3.28.0 and Splink 5.0.0. Ryzen 7 5800X3D, 8 cores and 16 threads, at most 9 GiB of memory per process. Persons were measured in a second campaign on the same day. One campaign for the rest, all tools alternated on the same data: medians of three runs, of two at 1,000,000 records and for string-grouper at 100,000 news texts, each with what other programs used of the 16 threads before and after it: less than 1.5 in 98% of the runs. The import of each tool is not in the times.

Each tool has the setting with the best F1 on a validation sample of 30,000 places, 100,000 synthetic names or 10,000 news texts, and for GoldenMatch on places a sample of each size, among those tried ([all tools](../benchmarks/comparison/results/large-validation-linux-x86_64.jsonl), [GoldenMatch on names](../benchmarks/comparison/results/large-validation-goldenmatch-linux-x86_64.jsonl)). The validation shares no real text with the test up to 100,000 news texts and 1,000,000 places; the joined news texts of the larger sizes are made of halves of all of them. A second setting is also given where it says something: Univo's default for scores, 0.8, and Rensa with fewer bands, which takes less memory. F1 is on pairs, against the duplicates planted: real data also holds close records of its own, which count as errors for every tool. SemHash and Univo by meaning use the same model.

The copies are made by editing characters, which an edit distance measures best: this favours Univo's edit mode, GoldenMatch and Rensa's candidates as verified here over trigrams and models.

**Place names**, real: [GeoNames](https://www.geonames.org) (CC BY 4.0), its export of 2026-12-25, distinct names, one record in ten an edited copy.

| Tool | 10,000 | F1 | 100,000 | F1 | 300,000 | F1 | 1,000,000 | F1 | Peak at 1,000,000 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Univo, edit, 0.85 | **0.016 s** | 0.894 | **0.14 s** | 0.834 | **0.52 s** | 0.714 | **2.8 s** | 0.468 | 0.8 GiB |
| Univo, lexical, 0.8 | 0.023 s | 0.885 | 0.18 s | 0.827 | 0.64 s | 0.709 | 3.7 s | 0.474 | 0.9 GiB |
| Univo, semantic, 0.75 | 0.037 s | 0.592 | 0.54 s | 0.358 | 3.8 s | 0.195 | 38 s | 0.075 | 1.7 GiB |
| Rensa, 16 bands, then RapidFuzz | 0.063 s | 0.579 | 0.44 s | 0.560 | 1.6 s | 0.516 | 6.6 s | 0.391 | 2.5 GiB |
| Rensa, 32 bands, then RapidFuzz | 0.083 s | 0.857 | 0.85 s | 0.807 | 4.1 s | 0.703 | 26 s | 0.476 | 3.9 GiB |
| Rensa, 64 bands, then RapidFuzz | 0.20 s | 0.895 | 9.7 s | **0.840** | out of memory at 9 GiB |  | out of memory at 9 GiB |  |  |
| GoldenMatch, passes and threshold of each size | 0.27 s | **0.901** | 1.3 s | 0.808 | 6.5 s | **0.741** | 23 s | **0.554** | 1.6 GiB |
| string-grouper, 0.7 | 0.18 s | 0.665 | 1.9 s | 0.457 | 7.7 s | 0.296 | 46 s | 0.145 | 1.2 GiB |
| SemHash, 0.75 | 0.55 s | 0.542 | 4.4 s | 0.377 | 13.0 s | 0.280 | 71 s | 0.188 | 3.3 GiB |

**Company names**, synthetic, of [scale.py](../benchmarks/comparison/scale.py), one letter replaced in a copy.

| Tool | 10,000 | F1 | 100,000 | F1 | 300,000 | F1 | 1,000,000 | F1 | Peak at 1,000,000 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Univo, edit, 0.85 | **0.016 s** | 0.995 | **0.13 s** | 0.990 | **0.41 s** | 0.981 | **1.6 s** | 0.961 | 0.7 GiB |
| Univo, lexical, 0.8 | 0.023 s | 0.806 | 0.17 s | 0.805 | 0.59 s | 0.802 | 2.8 s | 0.794 | 0.7 GiB |
| Univo, lexical, 0.75 | 0.031 s | 0.907 | 0.31 s | 0.892 | 1.4 s | 0.864 | 7.2 s | 0.779 | 0.7 GiB |
| Univo, semantic, 0.7 | 0.038 s | 0.839 | 0.52 s | 0.779 | 3.6 s | 0.692 | 40 s | 0.499 | 1.4 GiB |
| GoldenMatch, windows of 8 characters, 0.9 | 0.17 s | **1.000** | 0.63 s | **1.000** | 1.9 s | **0.999** | 7.0 s | **0.997** | 1.7 GiB |
| Rensa, 16 bands, then RapidFuzz | 0.062 s | 0.777 | 0.48 s | 0.776 | 1.6 s | 0.765 | 6.1 s | 0.756 | 2.5 GiB |
| Rensa, 32 bands, then RapidFuzz | 0.078 s | 0.991 | 1.2 s | 0.981 | 6.3 s | 0.972 | 54 s | 0.953 | 5.9 GiB |
| Rensa, 64 bands, then RapidFuzz | 0.97 s | 0.995 | not run |  | not run |  | not run |  |  |
| string-grouper, 0.6 | 0.21 s | 0.921 | 2.6 s | 0.789 | 11.6 s | 0.647 | 86 s | 0.408 | 1.0 GiB |
| SemHash, 0.8 | 0.53 s | 0.765 | 4.0 s | 0.671 | 12.3 s | 0.571 | 67 s | 0.432 | 3.3 GiB |

**News texts** of about 38 words: [AG News](https://huggingface.co/datasets/fancyzhx/ag_news), real, up to 100,000; at the larger sizes, halves of its texts joined two by two, which are not real texts. Its page states no licence, and describes it as provided for research and other non-commercial activity: it is not redistributed here.

| Tool | 10,000 | F1 | 100,000 | F1 | 300,000 | F1 | 1,000,000 | F1 | Peak at 1,000,000 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Univo, edit, 0.85 | 0.074 s | **0.977** | 0.66 s | 0.829 | 3.7 s | **0.997** | 32 s | **0.991** | 2.2 GiB |
| Univo, edit, 0.9, not the choice of the validation | 0.077 s | 0.962 | 0.39 s | **0.870** | **1.2 s** | 0.985 | 5.8 s | 0.983 | 1.8 GiB |
| Univo, lexical, 0.8 | **0.043 s** | 0.814 | **0.36 s** | 0.701 | 1.3 s | 0.866 | **5.5 s** | 0.863 | 2.2 GiB |
| Univo, lexical, 0.65 | 0.12 s | 0.935 | 3.3 s | 0.701 | 21 s | 0.959 | 207 s (1 run) | 0.908 | 2.6 GiB |
| Univo, semantic, 0.85 | 0.050 s | 0.816 | 0.54 s | 0.528 | 2.9 s | 0.746 | 25 s | 0.582 | 1.8 GiB |
| Rensa, words, 32 bands, then RapidFuzz | 0.082 s | 0.930 | 0.94 s | 0.846 | 3.9 s | 0.956 | 22 s | 0.953 | 3.6 GiB |
| Rensa, words, 64 bands, then RapidFuzz | 1.3 s | 0.976 | out of memory at 9 GiB |  | out of memory at 9 GiB |  | out of memory at 9 GiB |  |  |
| SemHash, 0.8 | 0.52 s | 0.754 | 3.9 s | 0.494 | 15.2 s | 0.702 | 89 s | 0.597 | 3.5 GiB |
| string-grouper, 0.7 | 1.7 s | 0.895 | 30 s | 0.602 | not run |  | not run |  |  |

**Persons** of six fields, synthetic, from the names and places of the record datasets, one record in five a damaged copy. The settings were chosen on validation samples of each size, two of 10,000 and of 100,000 persons for most of them, one of 300,000 and of 1,000,000 ([every setting tried](../benchmarks/comparison/results/large-validation-persons-linux-x86_64.jsonl)): the minimum of each tool, which fields it compares by equality instead of as texts, and blocking rules left out. The first row of each tool has the best F1 there, or within 0.0004 of it, Splink's larger sample apart, described below; the others are faster ones. Another program used about one core during most of this campaign. Univo's time guided its development on two of these samples, and its best schema was first noticed on the sample of 1,000,000 shown here. On two others, one of them never used before, one or two runs each: 5.9 to 6.9 s and 0.991 for Univo, 3.1 to 3.2 s and 0.986 with the faster schema; 3.7 s and 0.981 for Splink, 3.3 to 3.4 s and 0.979 with its fastest one; 12.9 s and 0.978 to 0.979 for GoldenMatch.

| Tool | 10,000 | F1 | 100,000 | F1 | 300,000 | F1 | 1,000,000 | F1 | Peak at 1,000,000 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Univo, emails exact, 0.2 | 0.24 s | **0.996** | 0.73 s | **0.993** | 2.0 s | **0.993** | 6.1 s | **0.991** | 1.6 GiB |
| Univo, emails, dates and postcodes exact, 0.3 | **0.12 s** | 0.992 | **0.40 s** | 0.989 | **1.0 s** | 0.988 | **3.1 s** | 0.986 | 1.4 GiB |
| Univo, `suggest_schema`, 0.2 | 0.25 s | **0.996** | 0.81 s | **0.993** | 2.2 s | **0.993** | 6.8 s | **0.991** | 1.6 GiB |
| Splink, emails exact, 0.2 | 1.8 s | 0.985 | 2.0 s | 0.984 | 2.7 s | 0.983 | 5.3 s | 0.981 | 4.0 GiB |
| Splink, emails and postcodes exact, 0.3 | 1.2 s | 0.985 | 1.5 s | 0.983 | 2.1 s | 0.982 | 3.7 s | 0.981 | 4.3 GiB |
| Splink, emails, dates and postcodes exact, 0.3 | 0.85 s | 0.984 | 1.1 s | 0.982 | 1.7 s | 0.981 | 3.4 s | 0.979 | 4.4 GiB |
| GoldenMatch, rules and threshold of each size | 0.36 s | **0.996** | 1.2 s | 0.986 | 3.4 s | 0.984 | 13.0 s | 0.979 | 2.3 GiB |
| GoldenMatch, no configuration | 0.52 s | 0.910 | 2.5 s | 0.671 | 7.4 s | 0.437 | out of memory at 9 GiB |  |  |

**Persons, linked**: the same persons, the records at even places as one source and the others as another, and only the pairs across them: `link` of Univo, `link_only` of Splink, and for GoldenMatch both sources deduplicated together, keeping the pairs across them, as its command line does with `--across-files-only`. The settings are those of the persons. Those of Univo and Splink were confirmed on validation samples split the same way, up to 300,000.

| Tool | 10,000 | F1 | 100,000 | F1 | 300,000 | F1 | 1,000,000 | F1 | Peak at 1,000,000 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Univo, emails exact, 0.2 | 0.22 s | **0.997** | 0.65 s | **0.994** | 1.6 s | **0.992** | 5.0 s | **0.991** | 1.6 GiB |
| Univo, emails, dates and postcodes exact, 0.3 | **0.11 s** | 0.993 | **0.38 s** | 0.989 | **0.95 s** | 0.988 | **2.7 s** | 0.986 | 1.5 GiB |
| Univo, `suggest_schema`, 0.2 | 0.22 s | **0.997** | 0.73 s | **0.994** | 1.8 s | **0.992** | 5.7 s | **0.991** | 1.6 GiB |
| Splink, emails exact, 0.2 | 1.9 s | 0.984 | 2.1 s | 0.984 | 2.9 s | 0.982 | 5.0 s | 0.982 | 3.9 GiB |
| Splink, emails and postcodes exact, 0.3 | 1.4 s | 0.984 | 1.6 s | 0.984 | 2.3 s | 0.982 | 4.0 s | 0.981 | 4.0 GiB |
| Splink, emails, dates and postcodes exact, 0.3 | 1.0 s | 0.984 | 1.2 s | 0.982 | 1.7 s | 0.981 | 3.6 s | 0.979 | 4.0 GiB |
| GoldenMatch, rules and threshold of each size | 0.36 s | 0.995 | 1.2 s | 0.986 | 3.5 s | 0.984 | 13.2 s | 0.978 | 2.5 GiB |

- **Where Univo is ahead.** Names, by edit distance: first in time at every size, on real places and on synthetic names. GoldenMatch, or Rensa on 100,000 places, has a better F1 there. Persons, deduplicated or linked, in F1 from 100,000, and in time at every size with the faster of its two schemas, whose F1 is also above those of Splink and GoldenMatch from 100,000.
- **Rensa with 64 bands finds as much**, or slightly more: 0.840 against 0.834 on 100,000 places, in 69 times the time and 28 times the memory. It exceeds 9 GiB on 100,000 news texts and 300,000 places.
- **Texts depend on the threshold.** The validation sample of 10,000 news texts chooses 0.85. With it, Univo has the best F1 at 10,000, 300,000 and 1,000,000, but not on 100,000 real texts, where it accepts more articles that are close without being copies than Rensa with 32 bands, verified at 0.9. It is also slower than that at 1,000,000, 32 s against 22, and about as fast at 300,000. At 0.9, it is ahead of Rensa in time from 100,000 and in F1, but that was seen on the test data, not chosen before.
- **The default mode is not made for this.** Univo's default compares names: it finds two thirds of the edited synthetic names at 0.8, since its score is strict on short words and short numbers, which often tell two entities apart. The copies here never do.
- **GoldenMatch finds more edited names**, 0.997 against 0.961 at 1,000,000, in four times the time. On places it also has the best F1 at 10,000, 300,000 and 1,000,000, in 8 to 17 times the time.
- **Persons: accuracy or time.** Univo's best schema has an F1 of 0.991 at 1,000,000, against 0.981 for Splink and 0.979 for GoldenMatch, but takes 6.1 s where Splink takes 3.7, and 3.4 with dates compared by equality too. With the same three fields by equality, Univo takes 3.1 s, 3 to 9% less than Splink on the three samples, for 0.986 against 0.979. Linked, 2.7 s against 3.6. Univo takes a third of Splink's memory. At 10,000, GoldenMatch finds as much as Univo.
- **Emails are compared by equality.** They are made from the names here, as they often are: compared as texts, two persons with close names seem to agree twice. By equality, F1 at 1,000,000 goes from 0.982 to 0.991 for Univo and from 0.944 to 0.981 for Splink, and both are faster. `suggest_schema` proposes this by itself, in 0.6 s more. GoldenMatch, which adds up scores, does better with emails as texts.
- **Splink's sample.** Splink draws pairs of records to learn how often values agree by chance, 1e6 by default. With emails by equality, 1e7 pairs add 0.002 to F1 on 1,000,000 validation persons, in 11.5 s instead of 5.3, 0.001 at 300,000 and nothing below. 1e9, which its documentation advises for the best results, was not run. Each of the four blocking rules left out in turn lowered its F1.
- **Large single lists of names are hard for every tool.** At 1,000,000 real places, close names that are different places outnumber the copies: GoldenMatch has the best F1, 0.554 against 0.468 to 0.474 for Univo. Search by meaning is not made for edited names, and its cost grows with the square of the records.
- **Removals.** Rensa's own deduplicator returns the records to remove, not pairs, so it is not in these tables. SemHash also does better by that measure, which every run gives.
- **GoldenMatch's settings.** Its pairs are all those inside its clusters. Above 750,000 records it leaves its `bucket` backend by default, for a slower one, so `bucket` is asked for. Its blocking was chosen for these tables among six sets of passes, on validation samples: on synthetic names, three windows of 8 characters, which take half the time of the first and last words with the first 8 characters, for the same F1; on places, those two words with three windows of 6 characters up to 300,000, and with the first 8 characters at 1,000,000. Blocks of more than 5,000 records are skipped (`skip_oversized`), such as that of names too short to have a window: without this, windows find more places, 0.89 instead of 0.79 on 30,000, in 38 times the time. The threshold on places is 0.85 at 10,000 and 0.9 above: chosen on 30,000 places only, 0.85 gave an F1 of 0.604, 0.512 and 0.290 on the test at the larger sizes, and these runs are in the file too. On persons the passes are those given to Splink, all of them at 10,000. Above, they leave out the persons who share a first name and a surname: namesakes otherwise join clusters, and F1 falls to 0.94 at 300,000. The threshold is 0.75, 0.74, 0.76 and 0.78 from the smallest size to the largest. Its probabilistic configuration, run once before, had an F1 of 0.888, 0.954 and 0.940 on persons in 27, 31 and 43 s.
- **Not measured.** Other CPUs; SemHash, string-grouper and records of several fields above 1,000,000; GoldenMatch on news texts, for which no setting was looked for.

Data: [text_corpora.py](../benchmarks/comparison/text_corpora.py) downloads both sources, builds the text files and says whether they are those measured, by SHA-256. GeoNames replaces its export every day, so a later download gives other names.

Scripts: [large_texts.py](../benchmarks/comparison/large_texts.py) and [large_persons.py](../benchmarks/comparison/large_persons.py), one process per tool in its own environment. [The runs on persons](../benchmarks/comparison/results/large-persons-2026-12-27-linux-x86_64.jsonl) and [the others](../benchmarks/comparison/results/large-review-3-2026-12-27-linux-x86_64.jsonl), with precision, recall, removals, memory and the load of other programs.

### Five and ten million names

One text field, on the same machine, each process under a limit of 9 GiB. Synthetic names with one copy in ten, one character apart. One run of each, Rensa on the day before the others. Time, then F1 on the pairs of copies.

| Tool | 5,000,000 | 10,000,000 | Peak at 5,000,000 |
| --- | --- | --- | --- |
| Univo, edit mode, minimum 0.88 | **4.6 s**, 0.948 | **11.7 s**, 0.928 | 2.3 GiB |
| Univo, default mode, minimum 0.8 | 20.5 s, 0.764 | 58.5 s, 0.728 | 2.3 GiB |
| GoldenMatch 3.28.0, windows of 8 characters, 0.9 | 42.9 s, **0.986** | out of memory | 6.7 GiB |
| Rensa, 16 bands, RapidFuzz 0.85 | out of memory | out of memory | |

- **Of these three tools, only Univo finishes 10,000,000 names within 9 GiB.** SemHash and string-grouper were not run at these sizes.
- **GoldenMatch finds more** where it finishes, in nine times the time: recall 1.000 against 0.939, precision 0.973 against 0.957. Its windows suit these names, whose one edit, a letter replaced, moves no other letter. With the passes published before it took 211 s.
- **The minimum depends on the size.** More names are alike by chance: 0.85, chosen on 100,000 names, gives an F1 of 0.766 at 10,000,000. 0.88 was chosen on another sample of 5,000,000 and of 10,000,000. The threshold of GoldenMatch was chosen on 100,000 names and its passes on 100,000 and 1,000,000; Rensa has 16 bands because 32, better on validation, take more memory.
- **Rensa** takes 15.7 s and 4.8 GiB for 2,000,000 names, for an F1 of 0.748. More bands find more pairs and take more memory.
- **Real names.** On 9,203,844 places of GeoNames, copies included, Univo takes 29.7 s in edit mode at 0.85 and, on the day before, 77 s in the default mode, with 7.9 GiB: 20 million pairs of places have nearly the same name, 5% of them copies, so F1 is below 0.1. A name alone does not identify a place. GoldenMatch, with five passes at 0.85, and Rensa ran out of memory. With its former three passes GoldenMatch had not finished after 30 minutes.
- **Splink** is not in this table: a single column is not its use.

[Script](../benchmarks/comparison/ten_million.py), which makes the same data, and [every run](../benchmarks/comparison/results/ten-million-linux-x86_64.jsonl), with those of the validation.

## Reproduce

Build the corpus from the ROR archive, whose SHA-256 the builder checks. Install SemHash 0.5.0 in its own environment; it is not a dependency of Univo.

```bash
python tools/quality/build_quality_corpus.py v2.14-2026-10-06-ror-data.zip --output /tmp/ror-pairs.jsonl
MODEL=/path/to/default-model     # tools/build_default_model.py, or the Hugging Face cache
python tools/quality/evaluate_quality.py /tmp/ror-pairs.jsonl --mode semantic --model-path $MODEL \
  --critical tests/fixtures/critical/cases.jsonl --output /tmp/quality.json
for tool in univo-exact univo-lexical univo-semantic; do
  python -I benchmarks/comparison/dedupe.py /tmp/ror-pairs.jsonl --tool $tool --model-path $MODEL --output /tmp/ror-$tool.json
done
semhash-env/bin/python -I benchmarks/comparison/dedupe.py /tmp/ror-pairs.jsonl --tool semhash --model-path $MODEL --output /tmp/ror-semhash.json
python -I benchmarks/comparison/critical.py tests/fixtures/critical/cases.jsonl --tool univo-semantic --model-path $MODEL --output /tmp/critical.json
python -I benchmarks/comparison/scale.py --tool univo-semantic --retrieval exact --records 100000 --model-path $MODEL
python -I benchmarks/comparison/check_or_add.py --model-path $MODEL
```

Run the timed commands one at a time, on mains power, with no other heavy workload. The [first comparison](../benchmarks/comparison/results/scale.jsonl), before parallel scoring, found SemHash 9 to 16 times faster; it led to parallel scoring and the blocked dense scan.
