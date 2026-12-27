# Record datasets

Univo on seven public datasets of records with several fields and known duplicates, next to [Splink](https://github.com/moj-analytical-services/splink) 5.0.0 where Splink publishes its own settings for the dataset.

| Dataset | Task | Records | True pairs | Source |
| --- | --- | --- | --- | --- |
| `febrl3` | Deduplicate synthetic persons, up to five altered copies each | 5,000 | 6,538 | Febrl, from [splink_datasets](https://github.com/moj-analytical-services/splink_datasets) |
| `febrl4` | Link 5,000 synthetic persons to one altered copy of each | 10,000 | 5,000 | Febrl, same repository |
| `historical_50k` | Deduplicate historical persons from Wikidata, with errors and missing values, about ten records per person | 50,578 | 303,961 | same repository |
| `dblp_acm` | Link publications of DBLP and of the ACM Digital Library | 4,910 | 2,224 | [Leipzig benchmark datasets](https://dbs.uni-leipzig.de/research/projects/benchmark-datasets-for-entity-resolution) |
| `abt_buy` | Link products of two shops, described in free text | 2,173 | 1,097 | same site |
| `chicago` | Deduplicate early childhood sites from 9 public lists | 3,337 | 6,608 | the example of [Dedupe](https://github.com/dedupeio/dedupe-examples) (MIT) |
| `restaurants` | Deduplicate the restaurants of two guides, Fodor's and Zagat | 864 | 112 | the benchmark of [Dedupe](https://github.com/dedupeio/dedupe) |

The last two only serve the [comparison with answers from a person](#answers-from-a-person).

No file is redistributed here: each is downloaded from its publisher at a pinned location and checked by SHA-256 ([record_datasets.py](record_datasets.py)).

## Results

Test half of each dataset, with the schema and the threshold chosen on the validation half. Both Univo modes are measured on one build, the one that adds `min_probability`: by score it writes the pairs and scores of 1.0.2 on the five datasets; by probability is `find(min_probability=...)`, weights learned from the records without labels. Python 3.14; Splink 5.0.0 on DuckDB, Python 3.12; Apple M2.

| Dataset | Tool | Pairs: precision / recall | Pairs: F1 | Entities: F1 (precision / recall) | Seconds |
| --- | --- | --- | --- | --- | --- |
| `febrl3` | Univo, by score | 100.0% / 99.7% | 0.998 | 0.999 (100.0% / 99.8%) | 0.7 |
| | Univo, `group` | | | 0.986 (100.0% / 97.2%) | 0.3 |
| | Univo, by probability | 100.0% / 99.9% | **1.000** | **1.000** (100.0% / 100.0%) | 0.7 |
| | Splink | 99.8% / 99.2% | 0.995 | 0.998 (100.0% / 99.6%) | 0.8 |
| `febrl4` | Univo, by score, `search` | 99.9% / 100.0% | 0.999 | linking | 7.2 |
| | Univo, by probability | 100.0% / 100.0% | **1.000** | linking | **0.9** |
| | Splink | 100.0% / 99.9% | 0.999 | linking | 2.0 |
| `historical_50k` | Univo, by score | 86.8% / 72.6% | 0.791 | 0.581 (55.5% / 61.0%) | 16.6 |
| | Univo, `group` | | | 0.713 (94.0% / 57.4%) | 11.2 |
| | Univo, by probability | 92.4% / 83.9% | **0.879** | **0.922** (96.4% / 88.4%) | 4.8 |
| | Splink | 93.6% / 65.9% | 0.773 | 0.840 (90.3% / 78.5%) | **3.7** |
| `dblp_acm` | Univo, by score, `search` | 98.2% / 97.8% | **0.980** | linking | 0.8 |
| | Univo, by probability | 95.2% / 97.3% | 0.962 | linking | 0.4 |
| `abt_buy` | Univo, by score, `search` | 57.5% / 51.9% | **0.546** | linking | under 0.1 |
| | Univo, by probability | 73.0% / 33.3% | 0.457 | linking | 0.3 |

- **Pairs.** Every pair scoring at least the threshold, against the true pairs.
- **Entities.** What a deduplicated table needs: the pairs kept at a threshold are closed transitively into groups, and every pair of records of one group counts as found. One wrong pair then joins two entities. `group` is Univo's own grouping, which joins records only when every pair of the group reaches the threshold: it is measured as it is, without closing.
- **Seconds.** From the records in memory to the scored pairs in memory, on the test half. For Splink and for Univo by probability this includes learning the weights. By score it is the time at the lowest score written, 0.5, or 0.6 on `historical_50k`; by probability, at a minimum of 0.05. One run each, on mains, in one session: an order of magnitude, not a measurement to publish.

**Groups made by each tool.** Above, the pairs of every tool are closed the same way. [record_groups.py](record_groups.py) lets each tool group the records itself, chooses its settings on the validation half, and measures the test half once:

| Dataset | Tool | Entities: F1 (precision / recall) | Largest group |
| --- | --- | --- | --- |
| `febrl3` | Univo, `group(min_probability=0.3)` | **1.000** (100.0% / 100.0%) | 6 |
| | GoldenMatch 3.28.0, probabilistic, link threshold 0.4 | **1.000** (100.0% / 100.0%) | 6 |
| `historical_50k` | Univo, `group(min_probability=0.3)` | **0.947** (98.1% / 91.6%) | 37 |
| | GoldenMatch 3.28.0, zero configuration | 0.840 (96.1% / 74.5%) | 66 |

On that half of `historical_50k`, Univo takes 0.63 s and GoldenMatch 5.5 s with its probabilistic configuration, which gives the same groups as its zero configuration here (Ryzen 7 5800X3D, medians of three runs, each tool alone). Univo was tried at 8 minimum probabilities, GoldenMatch at 7 link thresholds and with zero configuration, both on two sets of columns ([results-groups.json](results-groups.json)). The rule by which Univo joins groups was itself chosen on the validation half ([groups](../../docs/design/groups.md#entities)). GoldenMatch publishes 0.827 on the pairs of the whole dataset, by its own protocol.

**Without any setting.** [record_automatic.py](record_automatic.py) gives each tool the whole table, identifier included and truth left out, and nothing else: `suggest_schema` then `group(min_probability=0.9)` for Univo, `dedupe_df` for GoldenMatch, with its zero configuration and with the one its `auto_configure_probabilistic_df` makes. Entities of the test halves, F1 (precision / recall), and seconds:

| Dataset | Univo | GoldenMatch 3.28.0, zero configuration | GoldenMatch 3.28.0, probabilistic |
| --- | --- | --- | --- |
| `chicago` | **0.911** (96.3% / 86.5%), 0.11 s | 0.875 (91.7% / 83.6%), 15.6 s | 0.875 (91.7% / 83.6%), 3.1 s |
| `restaurants` | **0.855** (100.0% / 74.6%), 0.06 s | 0.593 (96.4% / 42.9%), 0.48 s | 0.642 (76.1% / 55.6%), 2.8 s |
| `febrl3`, synthetic | **1.000** (100.0% / 100.0%), 0.20 s | 0.989 (99.8% / 97.9%), 0.39 s | 0.999 (100.0% / 99.8%), 4.3 s |
| `febrl4`, synthetic, as one table | **1.000** (100.0% / 100.0%), 0.30 s | 0.994 (100.0% / 98.7%), 0.48 s | 0.997 (99.8% / 99.6%), 5.5 s |
| `historical_50k` | **0.940** (98.3% / 90.0%), 0.65 s | 0.840 (96.1% / 74.6%), 20.1 s | 0.840 (96.1% / 74.6%), 5.7 s |
| 100,000 synthetic persons | **0.998** (100.0% / 99.6%), 0.92 s | 0.668 (53.6% / 88.5%), 2.6 s | 0.894 (84.3% / 95.2%), 34.4 s |

Medians of three alternated runs, each alone, on a Ryzen 7 5800X3D with another program using one to two of its 16 threads, without the import of the tools ([runs](results-automatic-linux-x86_64.jsonl)). The rules of `suggest_schema` and its 0.9 were chosen on the validation halves and on other synthetic persons, `febrl4` left aside ([rules](../../docs/design/suggested-schema.md)); GoldenMatch had nothing to choose. The maker of the synthetic persons writes emails from names, which a rule of Univo handles: read that row as an illustration. Both product and publication sets are missing: their publisher's site was down.

**Current weights.** The rows by probability are those of the first version of the weights. Now, on the test half of `historical_50k`, precision 92.6%, recall 83.4%, F1 0.878; entities 0.922 (97.3% / 87.6%); 2.7 s, against 4.2 s for Splink in the same session on a Ryzen 7 5800X3D, medians of three runs ([results-linux-x86_64.json](results-linux-x86_64.json), written by the first run).

**What this shows.**

- **Clean records: no difference.** On Febrl, where most fields are present and altered copies stay close, every tool finds nearly every pair.
- **By score, entities on `historical_50k` are far behind.** With ten records per person, a deduplicated table depends on chaining pairs. The score is a mean of field similarities: its wrong pairs score high enough to join entities, so closing them drops precision to 55%, and `group`, which does not chain, keeps precision and loses recall.
- **By probability, Univo passes Splink there**, on pairs and on entities, with the same kind of model. On that half it takes 4.8 s, against 16.6 s by score and 3.7 s for Splink.
- **A well chosen schema still wins on easy linking.** On `dblp_acm` the score with title, authors and year reaches 0.980; weights reach 0.962.
- **Free text: weak either way.** On `abt_buy` the product names and descriptions carry everything; weights have nothing to weigh.

**Probabilities against labels**, test half of `historical_50k`, schema with every field:

| Probability given | Pairs | Mean given | True |
| --- | --- | --- | --- |
| 0.05 to 0.5 | 43,069 | 0.164 | 0.299 |
| 0.5 to 0.9 | 13,622 | 0.726 | 0.792 |
| 0.9 to 0.99 | 14,961 | 0.961 | 0.960 |
| 0.99 to 0.999 | 14,789 | 0.996 | 0.995 |
| 0.999 and more | 78,623 | 1.000 | 1.000 |

Above 0.9 the probability given is the share of true pairs; below, it understates it.

**One record for each group.** [record_merge.py](record_merge.py) leaves out the originals of Febrl 3 and asks each tool for their values, from the true groups of two to five copies. On the test half, 387 groups and 3,791 values: Univo's `merge` finds 89.7% with its default rule. GoldenMatch 3.28.0 finds 74.3% with its default rule and 88.1% with its majority vote, the best of the four of its rules that read the values alone ([results-merge.json](results-merge.json)). Febrl is synthetic, and the groups are given: this measures the choice of the values, not who is who.

## Answers from a person

[record_labels.py](record_labels.py) lets Univo and [Dedupe](https://github.com/dedupeio/dedupe) 3.0.3 each ask its own questions, one at a time, and gives the true answer. Each tool then groups the records itself. F1 on the pairs inside the groups, test half: mean, median, then lowest and highest of 20 seeds (5 on `historical_50k`):

| Dataset | Tool | No answer | 10 | 20 | 40 | 80 |
| --- | --- | --- | --- | --- | --- | --- |
| `chicago` | Univo | 0.931, 0.933 (0.926-0.935) | **0.923**, 0.925 (0.889-0.935) | **0.930**, 0.933 (0.907-0.936) | 0.928, 0.930 (0.910-0.937) | **0.923**, 0.921 (0.916-0.938) |
| | Dedupe | cannot | 0.866, 0.909 (0.451-0.951) | 0.889, 0.911 (0.679-0.962) | 0.914, 0.933 (0.802-0.958) | 0.888, 0.919 (0.708-0.949) |
| `restaurants` | Univo | 0.855 | **0.875** | 0.848 | 0.866 | 0.875 |
| | Dedupe | cannot | 0.825, 0.870 (0.535-0.941) | **0.916**, 0.925 (0.736-0.941) | **0.935**, 0.933 (0.924-0.941) | **0.935**, 0.942 (0.915-0.942) |
| `historical_50k` | Univo | 0.944, 0.943 (0.943-0.946) | 0.943, 0.949 (0.919-0.952) | 0.932, 0.943 (0.903-0.947) | 0.938, 0.939 (0.926-0.944) | 0.941, 0.943 (0.937-0.946) |
| | Dedupe | cannot | not measured | | | |

- **Restaurants: Dedupe is ahead from 20 answers on.** One guide writes "3393 peachtree rd.", the other the same with the name of the building. Univo took these for two addresses until its weights read [held words](../../docs/reference/scoring.md#held-words): the F1 was 0.696 without answers, and 0.679 to 0.792 with some. It is now 0.85 to 0.88 whatever the answers, which bring little. After 10 of them it is above the mean of Dedupe, and 0.5 points above its median. The test half is small, 63 true pairs: one of them is 1.6 points of recall.
- **Chicago: Univo is ahead by the mean, and close by the median.** Its mean is 0.923 to 0.931, against 0.866 to 0.914 for Dedupe, whose worst draws are far below. Its median is ahead by 1.6 points after 10 answers, 2.2 after 20 and 0.2 after 80, and behind by 0.3 after 40. Without held words it was 0.903 to 0.913. Univo is as good without any answer as with them.
- **`historical_50k`: answers do not help.** Fifty thousand records with ten each teach enough by themselves: answers lose up to 1.1 points on average, after 20 of them, and one draw in five then loses 4. Before held words the largest loss was 0.6 points.
- **`historical_50k` with Dedupe: not measured.** With the field types used here, its training step exceeds 9 GiB. It keeps the pairs of each blocking rule among at most 5,000 records, so this comes from the fields and not from the size of the table. With the postcode compared exactly and the missing names filled, that step takes 55 s and 7.6 GiB; its grouping was not completed.
- **Settings.** The lowest probability of Univo and the threshold of Dedupe are chosen among 0.1, 0.2, 0.3, 0.5, 0.7 and 0.9 on the validation half, by the mean, for each number of answers. Dedupe has the fields of its own example and of its own benchmark; Univo the same columns. The questions concern the half that is then grouped, as in real use, so the labelled pairs are among those measured, for both.
- **Seconds to group, one tool at a time.** Univo, on every thread, 0.08 s on half of `chicago` and 0.05 s on half of `restaurants`. Dedupe, on one core and from saved answers, 6.4 s and 1.1 s, of which 5 to 6 s and 1.0 s prepare the training; in the program that has just asked its questions, 0.2 to 1.2 s and 0.1 s.
- **The test half was measured several times for Univo.** The first time, with larger corrections, answers cost up to 1.8 points on `historical_50k`. The validation half showed the same, and a smaller size was chosen there ([labels](../../docs/design/labels.md#how-it-was-chosen)). The next one only added seeds and the thresholds 0.1 and 0.2. The last two came with held words: a first version, without its limit of 20 records, had 0.865 and 0.917 without answers. It was given up on validation, for what it did to another schema of `historical_50k` ([search](../../docs/design/search.md#held-words)).
- **Dedupe ran with BTrees 5.2**: with 6.5, which its installation chose here, it fails.

Numbers, with the F1 of every seed: [results-labels.json](results-labels.json).

The spike [field-weights](../spikes/field-weights/results.md) is the prototype this mode came from.

## Method

- **Split.** Records are split in two halves by a hash of their entity, so every record of an entity, and both sides of a true link, land in the same half. For the Leipzig datasets an entity is a connected set of mapped records.
- **Choice on validation.** Each tool gets, per rule, its variant and threshold on the validation half; the test half is measured once with them. The rules are the best F1 on pairs, the best recall with at least 95% precision ([results.json](results.json)), and the best F1 on entities, over 60 quantiles of the scores.
- **Univo.** A few schemas per dataset, written from the meaning of the columns ([record_pairs_univo.py](record_pairs_univo.py)), each ranked by its score and by its score times its coverage. Deduplication calls `find`. Linking adds the first source and calls `search` for each record of the second, keeping ten matches.
- **Splink.** The comparisons, blocking rules and training steps of its own example notebooks for these three datasets, at commit `f319070e` ([record_pairs_splink.py](record_pairs_splink.py)). It learns its parameters from the records it scores, without labels, so each half is trained and scored on its own. Pairs are ranked by match weight.
- **True pairs.** For deduplication, every pair of records of one entity. For linking, the pairs of the published mapping.

## Reproduce

Splink is installed in its own environment; it is not a dependency of Univo. `historical_50k` needs `pyarrow` to be read once, which that environment has.

```bash
DATA=/tmp/records-data PAIRS=/tmp/records-pairs
splink-env/bin/python benchmarks/records/record_datasets.py --cache $DATA
MODEL=/path/to/default-model     # for the semantic schemas of dblp_acm and abt_buy
for d in febrl3 febrl4 dblp_acm abt_buy; do
  python -I benchmarks/records/record_pairs_univo.py --dataset $d --cache $DATA --output $PAIRS/$d-univo.json --model-path $MODEL
done
python -I benchmarks/records/record_pairs_univo.py --dataset historical_50k --floor 0.6 --cache $DATA --output $PAIRS/historical_50k-univo.json
for d in febrl3 historical_50k; do
  python -I benchmarks/records/record_pairs_univo.py --group --dataset $d --cache $DATA --output $PAIRS/$d-univo-group.json
done
for d in febrl3 febrl4 dblp_acm abt_buy historical_50k; do
  python -I benchmarks/records/record_pairs_univo.py --probability --dataset $d --cache $DATA --output $PAIRS/$d-univo-probability.json --model-path $MODEL
done
for d in febrl3 febrl4 historical_50k; do
  splink-env/bin/python -I benchmarks/records/record_pairs_splink.py --dataset $d --cache $DATA --output $PAIRS/$d-splink.json
done
python -I benchmarks/records/record_quality.py --cache $DATA --pairs $PAIRS --output benchmarks/records/results.json
for d in febrl3 historical_50k; do
  python -I benchmarks/records/record_groups.py univo --dataset $d --cache $DATA --output /tmp/groups/$d-univo.json
  goldenmatch-env/bin/python -I benchmarks/records/record_groups.py goldenmatch --dataset $d --cache $DATA --output /tmp/groups/$d-goldenmatch.json
done
python -I benchmarks/records/record_merge.py univo --cache $DATA --output /tmp/merge/univo.json
goldenmatch-env/bin/python -I benchmarks/records/record_merge.py goldenmatch --cache $DATA --output /tmp/merge/goldenmatch.json
python -I benchmarks/records/record_labels.py univo --seeds 5 --dataset historical_50k --cache $DATA --output /tmp/labels/historical_50k-univo.json
for d in chicago restaurants; do
  python -I benchmarks/records/record_labels.py univo --dataset $d --cache $DATA --output /tmp/labels/$d-univo.json
  dedupe-env/bin/python -I benchmarks/records/record_labels.py dedupe --dataset $d --cache $DATA --output /tmp/labels/$d-dedupe.json
done
```

## Limits

- **Splink only where it publishes settings.** For `dblp_acm` and `abt_buy` there is no Splink example, and settings written here would not be a fair reference.
- **Dedupe is only measured with answers**, on two datasets of its own.
- **Other published figures use other protocols**, often a classifier trained on labelled candidate pairs: they do not compare with these.
- **Times** are single runs.
- **The validation half chose schemas and thresholds**, for Univo by score among 6 to 8 variants per dataset, by probability among 3 or 4, for Splink the threshold only.
- **Linking by probability** calls `find` on both sources together and keeps the pairs across them: chance agreement is then counted inside each source too.
- **The probability table is one dataset**, and a synthetic one.
