# From pairs by probability to entities

2026-12-21, base `e315368`, Linux x86-64. **A Python prototype over the pairs `find(min_probability=...)` returns.** The strategy it retains is now `Finder.resolve`, in Rust: [what an entity is](../../../docs/design/entities.md).

## Question

`find(min_probability=...)` returns pairs, and a deduplicated table needs entities. The [record benchmark](../../records/README.md) closes the pairs transitively, in its own script: its entity F1 of 0.922 on `historical_50k` is not something a user can call. `group` is the only grouping of the API: it works by score, asks for every pair, and reaches 0.713.

A closure is also said to be fragile: one wrong pair joins two entities whole. Is it, and is there a way to go from pairs to entities that keeps its F1 and that a wrong pair does not ruin?

## Protocol

[entity_resolution.py](entity_resolution.py) reads the pairs written by `record_pairs_univo.py --probability`, down to a probability of 0.05, on the two deduplication datasets, `febrl3` and `historical_50k`. The schema is the one the record benchmark chooses on validation. A **link** is a pair at or above the lowest probability asked.

| Strategy | Joins | Reads a pair that was not returned as |
| --- | --- | --- |
| closure | Records joined by any chain of links | Nothing |
| cliques | Groups whose every pair is a link, as `group` | A refusal |
| bridges | As closure, without the links that nothing corroborates | Nothing, except that a link between two records that each have other links and none in common is dropped |
| share | Groups with at least a share of links among the pairs across them, corroborated links first, then each record moved where it has the most links | One pair without support: it lowers the share |
| evidence | Groups whose bits across them do not sum against | Evidence against, a fixed number of bits |

A pair that was not returned was below 0.05 or never a candidate: the file does not say which, and no strategy can tell. Every strategy but the closures stops at 100 records. No schema here has a veto, so vetoes are tested in the engine, not measured here.

- **Settings** are the best F1 on the validation half, over the grids of the script. The strategies were written on validation halves only.
- **Proposed setting.** For `share`, one setting for both datasets was fixed on validation before the test halves were read: a probability of 0.5 and a share of 0.3. It is not the best F1 of the grid: see [Reading](#reading).
- **The test halves are measured once** with these settings. The closure's own figure on them was already published by the record benchmark.
- **Wrong links.** Pairs of records of different entities are added at the highest weight of the half: 1, 10 or 100, over five draws with fixed seeds. First **wrong pairs**, two records taken at random. Then **wrong ties**, harder: one record tied to two records of another entity, as when it looks like that entity.

## Results

### Ten and ten

Two entities of ten records, every true pair found, and wrong links between them, the heaviest of all. Precision of the pairs inside entities, then recall:

| | One wrong pair | One record tied to two |
| --- | --- | --- |
| The pairs themselves | 98.9% / 100% | 97.8% / 100% |
| closure | **47.4%** / 100% | 47.4% / 100% |
| cliques | 98.6% / 80.0% | 97.0% / 72.2% |
| bridges | 100% / 100% | 47.4% / 100% |
| share, proposed | 100% / 100% | 100% / 100% |
| share of 0.1 | 100% / 100% | 47.4% / 100% |
| evidence, 1 bit against | 47.4% / 100% | 47.4% / 100% |

One wrong pair makes the closure add a hundred.

### Clean pairs

| Dataset | Strategy, setting | Validation F1 | Test F1 (precision / recall) | Largest, test | Links not followed, test |
| --- | --- | --- | --- | --- | --- |
| `historical_50k` | closure, 0.98 | 0.921 | 0.923 (97.1% / 87.9%) | 39 | 0 of 97,941 |
| | cliques, 0.05 | 0.786 | 0.784 (98.7% / 65.0%) | 20 | 66,216 of 165,064 |
| | bridges, 0.98 | 0.919 | 0.922 (98.5% / 86.6%) | 38 | 148 of 97,941 |
| | share, 0.8 and 0.1 | 0.943 | 0.946 (97.7% / 91.7%) | 39 | 946 of 113,236 |
| | evidence, 20 bits at most, 0.5 against | 0.941 | **0.947** (98.7% / 91.0%) | 36 | 4,088 of 121,995 |
| | **share, proposed**, 0.5 and 0.3 | 0.933 | 0.939 (98.2% / 89.9%) | 28 | 3,706 of 121,995 |
| `febrl3` | closure, 0.05 | 1.000 | 1.000 | 6 | 0 of 3,156 |
| | cliques, 0.05 | 0.997 | 0.999 (100.0% / 99.8%) | 6 | 4 of 3,156 |
| | bridges, 0.05 | 1.000 | 1.000 | 6 | 0 of 3,156 |
| | share, 0.05 and 0.1 | 1.000 | 1.000 | 6 | 0 of 3,156 |
| | evidence, 5 bits at most, 0.5 against | 1.000 | 1.000 | 6 | 0 of 3,155 |
| | **share, proposed**, 0.5 and 0.3 | 1.000 | 1.000 | 6 | 0 of 3,155 |

The largest true entity of `historical_50k` has 21 records. For `evidence`, the links counted are the pairs at 0.5 or more.

### With wrong links

Test halves. Mean F1, then the false pairs that each wrong pair, or each wrongly tied record, adds.

| Dataset | Strategy | Clean | Pairs: 1 | 10 | 100 | False pairs each, at 100 | Ties: 1 | 10 | 100 | False pairs each, at 100 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `historical_50k` | closure | 0.923 | 0.922 | 0.918 | 0.873 | 162.7 | 0.922 | 0.919 | 0.884 | 126.2 |
| | cliques | 0.784 | 0.784 | 0.783 | 0.777 | 0.9 | 0.784 | 0.783 | 0.775 | 1.7 |
| | bridges | 0.922 | 0.922 | 0.922 | 0.921 | 1.5 | 0.922 | 0.920 | 0.897 | 78.7 |
| | share, 0.8 and 0.1 | 0.946 | 0.946 | 0.946 | 0.946 | 1.2 | 0.946 | 0.945 | 0.931 | 45.1 |
| | evidence | 0.947 | 0.946 | 0.944 | 0.911 | 106.9 | 0.946 | 0.944 | 0.915 | 96.1 |
| | **share, proposed** | 0.939 | 0.939 | 0.939 | **0.938** | **0.6** | 0.939 | 0.938 | **0.937** | **3.0** |
| `febrl3` | closure | 1.000 | 0.997 | 0.971 | 0.774 | 18.4 | 0.998 | 0.979 | 0.753 | 20.8 |
| | cliques | 0.999 | 0.998 | 0.987 | 0.907 | 0.9 | 0.998 | 0.988 | 0.880 | 1.8 |
| | bridges | 1.000 | 1.000 | 0.999 | 0.980 | 1.3 | 0.998 | 0.979 | 0.754 | 20.7 |
| | share, 0.05 and 0.1 | 1.000 | 1.000 | 0.998 | 0.962 | 2.5 | 0.998 | 0.979 | 0.815 | 14.3 |
| | evidence | 1.000 | 0.997 | 0.971 | 0.814 | 14.2 | 0.998 | 0.979 | 0.804 | 15.1 |
| | **share, proposed** | 1.000 | 1.000 | 0.999 | **0.980** | 1.3 | 1.000 | 0.991 | **0.923** | 4.9 |

Validation halves give the same order, and are in [results.json](results.json). At 100 on validation, the closure falls to 0.876 with pairs and 0.885 with ties on `historical_50k`, the proposed setting from 0.933 to 0.933 and 0.931; on `febrl3`, the closure falls to 0.815 and 0.805, the proposed setting to 0.986 and 0.922.

### Each step of the retained strategy

The proposed setting without one step. Test halves.

| Without | `historical_50k`, clean | Ties: 100, false pairs each | `febrl3`, pairs: 100 | Ties: 100 |
| --- | --- | --- | --- | --- |
| Nothing | 0.939 | 0.937, 3.0 | 0.980 | 0.923 |
| Corroborated links first | 0.939 | 0.937, 3.1 | 0.958 | 0.923 |
| Cores first | 0.932 | 0.930, 6.1 | 0.980 | 0.915 |
| Moving records at the end | 0.936 | 0.929, 10.6 | 0.980 | 0.881 |

## Reading

- **The closure is as fragile as said.** Its F1 depends on having almost no wrong pair, which is why it needs a probability of 0.98: at 0.5 it falls to 0.417 on the validation half of `historical_50k`.
- **A share of links across groups keeps the F1 and resists.** The proposed setting is above the closure on clean pairs, 0.939 against 0.923, because it can start from a lower probability without chaining.
- **The best F1 on clean pairs is not the best choice.** `evidence` has it on test and is nearly as fragile as the closure: one very heavy wrong pair outweighs the absent ones. `share` at 0.1 has it on validation, and lets a record tied to two of ten carry both entities along: 40.4 false pairs for each on validation, against 4.6 at 0.3. The proposed setting gives up 0.010 of F1 on validation for that.
- **Dropping uncorroborated links is not enough**: it stops the wrong pairs and not the ties.
- **Cliques resist, and lose a third of the true pairs**: records of one person that miss different fields have no link.
- **Small entities stay exposed.** On `febrl3`, with two or three records per entity, one wrong record tied to two others is most of the evidence there is: 100 of them still take the F1 from 1.000 to 0.923.

## Limits

- **Two datasets, both synthetic, and only one is hard.** `febrl3` is solved by everything on clean pairs. The gain on `historical_50k` must be confirmed on records with real errors.
- **The wrong links are drawn at random.** Real ones come in clusters, between members of a family or branches of a company, and can corroborate each other.
- **The added links carry the highest weight** and are not explained by the records: this is harsh on strategies that read the weights, `evidence` first.
- **Validation chose the settings and shaped the strategies.** The test halves were read once, but the record benchmark had already published figures on them.
- **Fixed, not studied**: 100 records at most, 16 passes to move records, two records for a tie.
- **No timing here**: the machine was shared and loaded.

## Reproduce

Data as in the [record benchmark](../../records/README.md#reproduce), then:

```bash
for d in febrl3 historical_50k; do
  python -I benchmarks/records/record_pairs_univo.py --probability --dataset $d --cache $DATA --output $PAIRS/$d-univo-probability.json
done
python -I benchmarks/spikes/entity-resolution/entity_resolution.py --cache $DATA --pairs $PAIRS --output benchmarks/spikes/entity-resolution/results.json
```
