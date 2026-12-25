# Learned weights, kept while the index changes

2026-12-21, base `e315368`, x86-64 Linux, 16 cores shared with other builds, 4 threads. **The engine's own weights and reports, on validation halves only. No label is read to learn, and nothing here was measured on a test half.**

## Question

`find(min_probability=...)` learns its weights again at every call. An index that learns them once and keeps them applies them later to records they were not learned from. How far do those weights hold, and which part of a decision may be frozen?

A decision has two parts:

- **The weights**: `m` and `u` for each level of each field, and the prior. A fit learns them.
- **The counts**: how many records hold each value, which gives the bits of an equal value. They can follow the index at any time.

## Protocol

[weights_stability.rs](../../../crates/univo-engine/examples/weights_stability.rs) takes the validation half of a [record dataset](../../records/README.md), with the schema that benchmark uses by probability. It learns weights from a sample, applies them to **all** the records of the half, and compares the report with the one by weights learned from all.

- **Two kinds of samples.** Some records at random (`of the records`), as when a table is loaded in part: entities already seen come back. Every record of some entities at random (`of the entities`), as when an index grows with entities it never held.
- **Shares.** 10%, 30%, 50% and 80%, three samples each. A figure is the mean of the three.
- **What is frozen.** The weights only, with values counted over all the records; the counts only, with weights learned from all; or both. The last two use one sample per share.
- **Measures.** Precision, recall and F1 on pairs at three minimum probabilities, the best F1 over every threshold, and the probabilities given against labels.

## Results

### Pairs, weights kept

Precision / recall / F1. `historical_50k`: 25,700 records, 154,050 true pairs.

| Weights learned from | At 0.5 | At 0.9 | At 0.99 | Best F1 |
| --- | --- | --- | --- | --- |
| all the records | 97.2% / 79.1% / 0.872 | 99.2% / 72.0% / 0.834 | 99.8% / 62.7% / 0.770 | 0.881 |
| 10% of the records | 97.4% / 78.6% / 0.870 | 99.3% / 71.5% / 0.831 | 99.8% / 62.1% / 0.765 | 0.880 |
| 30% of the records | 97.1% / 79.2% / 0.872 | 99.2% / 72.2% / 0.836 | 99.8% / 62.9% / 0.771 | 0.881 |
| 50% of the records | 97.2% / 79.1% / 0.872 | 99.1% / 72.0% / 0.834 | 99.8% / 62.8% / 0.771 | 0.881 |
| 80% of the records | 97.2% / 79.1% / 0.872 | 99.2% / 72.0% / 0.834 | 99.8% / 62.6% / 0.770 | 0.881 |
| 10% of the entities | 88.2% / 85.5% / 0.868 | 97.2% / 79.1% / 0.872 | 99.4% / 71.1% / 0.829 | 0.880 |
| 30% of the entities | 93.5% / 82.9% / 0.879 | 98.2% / 76.5% / 0.860 | 99.5% / 67.9% / 0.807 | 0.880 |
| 50% of the entities | 95.4% / 80.9% / 0.876 | 98.7% / 74.4% / 0.848 | 99.7% / 65.7% / 0.792 | 0.881 |
| 80% of the entities | 96.9% / 79.5% / 0.874 | 99.1% / 72.6% / 0.838 | 99.8% / 63.5% / 0.776 | 0.881 |

`febrl3`: 2,623 records, 3,381 true pairs.

| Weights learned from | At 0.5 | At 0.9 | At 0.99 | Best F1 |
| --- | --- | --- | --- | --- |
| all the records | 100.0% / 99.8% / 0.999 | 100.0% / 99.7% / 0.999 | 100.0% / 99.5% / 0.998 | 0.999 |
| 10% of the records | 100.0% / 99.3% / 0.997 | 100.0% / 99.0% / 0.995 | 100.0% / 98.6% / 0.993 | 0.998 |
| 30% of the records | 100.0% / 99.8% / 0.999 | 100.0% / 99.7% / 0.999 | 100.0% / 99.5% / 0.998 | 0.999 |
| 50% of the records | 100.0% / 99.8% / 0.999 | 100.0% / 99.7% / 0.999 | 100.0% / 99.5% / 0.998 | 0.999 |
| 80% of the records | 100.0% / 99.8% / 0.999 | 100.0% / 99.7% / 0.999 | 100.0% / 99.5% / 0.998 | 0.999 |
| 10% of the entities | 100.0% / 99.8% / 0.999 | 100.0% / 99.8% / 0.999 | 100.0% / 99.6% / 0.998 | 0.999 |
| 30% of the entities | 100.0% / 99.8% / 0.999 | 100.0% / 99.8% / 0.999 | 100.0% / 99.6% / 0.998 | 0.999 |
| 50% of the entities | 100.0% / 99.8% / 0.999 | 100.0% / 99.8% / 0.999 | 100.0% / 99.6% / 0.998 | 0.999 |
| 80% of the entities | 100.0% / 99.8% / 0.999 | 100.0% / 99.7% / 0.999 | 100.0% / 99.6% / 0.998 | 0.999 |

### Probabilities against labels, weights kept

`historical_50k`, mean probability given / share of true pairs:

| Probability given | All | 10% of the records | 30% | 50% | 10% of the entities | 30% | 50% | 80% |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 0.05 to 0.5 | 0.152 / 0.286 | 0.157 / 0.318 | 0.154 / 0.282 | 0.154 / 0.284 | 0.153 / 0.054 | 0.149 / 0.113 | 0.151 / 0.188 | 0.155 / 0.266 |
| 0.5 to 0.9 | 0.731 / 0.804 | 0.734 / 0.813 | 0.729 / 0.797 | 0.731 / 0.807 | 0.696 / 0.412 | 0.709 / 0.598 | 0.722 / 0.695 | 0.732 / 0.790 |
| 0.9 to 0.99 | 0.960 / 0.953 | 0.961 / 0.960 | 0.960 / 0.952 | 0.960 / 0.950 | 0.959 / 0.814 | 0.960 / 0.885 | 0.960 / 0.913 | 0.961 / 0.946 |
| 0.99 to 0.999 | 0.996 / 0.991 | 0.996 / 0.992 | 0.996 / 0.990 | 0.996 / 0.990 | 0.996 / 0.964 | 0.996 / 0.976 | 0.996 / 0.988 | 0.996 / 0.989 |
| 0.999 and more | 1.000 / 0.999 | 1.000 / 0.999 | 1.000 / 0.999 | 1.000 / 0.999 | 1.000 / 0.998 | 1.000 / 0.999 | 1.000 / 0.999 | 1.000 / 0.999 |

`febrl3` has about 24 pairs between 0.05 and 0.999, too few to say anything of calibration.

### How far the weights move

In bits. `Prior` is the sample's less that of all the records. `m` and `u` are the mean over fields and levels of the bits their change is worth. `Pair` is how far the weight of a pair moves, with its counts following the index.

| Dataset | Sample | Records | Prior | `m` | `u` | Pair, median | Pair, 95% |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `historical_50k` | 10% of the records | 2,570 | -0.13 | 0.38 | 0.12 | 0.23 | 0.82 |
| `historical_50k` | 30% of the records | 7,710 | +0.12 | 0.36 | 0.07 | 0.20 | 0.64 |
| `historical_50k` | 50% of the records | 12,850 | +0.09 | 0.26 | 0.09 | 0.12 | 0.39 |
| `historical_50k` | 80% of the records | 20,560 | +0.01 | 0.26 | 0.06 | 0.07 | 0.35 |
| `historical_50k` | 10% of the entities | 2,559 | +3.30 | 0.35 | 0.76 | 0.31 | 1.40 |
| `historical_50k` | 30% of the entities | 7,688 | +1.97 | 0.30 | 0.35 | 0.19 | 0.94 |
| `historical_50k` | 50% of the entities | 12,756 | +1.13 | 0.23 | 0.19 | 0.15 | 0.64 |
| `historical_50k` | 80% of the entities | 20,437 | +0.29 | 0.25 | 0.10 | 0.08 | 0.47 |
| `febrl3` | 10% of the records | 262 | -0.07 | 0.85 | 0.93 | 1.34 | 13.23 |
| `febrl3` | 30% of the records | 787 | -0.05 | 0.16 | 0.37 | 0.32 | 0.92 |
| `febrl3` | 50% of the records | 1,312 | +0.05 | 0.13 | 0.09 | 0.23 | 0.78 |
| `febrl3` | 80% of the records | 2,098 | +0.02 | 0.11 | 0.05 | 0.16 | 0.60 |
| `febrl3` | 10% of the entities | 277 | +3.33 | 0.25 | 1.76 | 2.55 | 6.38 |
| `febrl3` | 30% of the entities | 809 | +1.77 | 0.15 | 0.75 | 1.26 | 3.09 |
| `febrl3` | 50% of the entities | 1,328 | +1.05 | 0.13 | 0.28 | 0.60 | 1.68 |
| `febrl3` | 80% of the entities | 2,106 | +0.36 | 0.11 | 0.10 | 0.27 | 0.73 |

### Which part may be frozen

F1 at 0.9, and in brackets how far 95% of the pairs move at most, in bits. One sample per share.

| Dataset | Sample | Weights kept | Counts kept | Both kept |
| --- | --- | --- | --- | --- |
| `historical_50k` | 10% of the records | 0.833 (0.69) | 0.829 (4.70) | 0.828 (4.78) |
| `historical_50k` | 30% of the records | 0.837 (0.64) | 0.837 (3.31) | 0.840 (3.34) |
| `historical_50k` | 50% of the records | 0.835 (0.35) | 0.836 (2.23) | 0.837 (2.24) |
| `historical_50k` | 80% of the records | 0.836 (0.42) | 0.835 (0.98) | 0.836 (1.02) |
| `historical_50k` | 10% of the entities | 0.873 (1.63) | 0.806 (8.46) | 0.834 (12.33) |
| `historical_50k` | 30% of the entities | 0.862 (0.79) | 0.815 (6.29) | 0.843 (7.32) |
| `historical_50k` | 50% of the entities | 0.849 (0.48) | 0.821 (4.73) | 0.836 (5.33) |
| `historical_50k` | 80% of the entities | 0.837 (0.44) | 0.829 (2.64) | 0.831 (2.65) |
| `febrl3` | 10% of the records | 0.994 (16.57) | 0.998 (10.23) | 0.993 (21.24) |
| `febrl3` | 30% of the records | 0.999 (0.74) | 0.999 (6.17) | 0.999 (6.11) |
| `febrl3` | 50% of the records | 0.999 (0.82) | 0.999 (5.88) | 0.999 (5.72) |
| `febrl3` | 80% of the records | 0.999 (0.43) | 0.999 (4.37) | 0.999 (4.35) |
| `febrl3` | 10% of the entities | 0.999 (6.35) | 0.998 (16.46) | 0.997 (22.37) |
| `febrl3` | 30% of the entities | 0.999 (3.24) | 0.998 (9.81) | 0.998 (11.95) |
| `febrl3` | 50% of the entities | 0.999 (1.67) | 0.999 (6.37) | 0.998 (7.15) |
| `febrl3` | 80% of the entities | 0.999 (0.66) | 0.999 (4.84) | 0.999 (4.35) |

## Reading

- **The weights can be reused.** Learned from 10% of the records of `historical_50k`, F1 at 0.9 is 0.831 against 0.834, and the best F1 0.880 against 0.881. From 30% of the records on, F1 is that of a full fit to within 0.002.
- **`m` and `u` hold; the prior moves.** With new entities the ranking stays as good, best F1 0.880 or 0.881 at every share, but the prior learned is too high. Two records taken at random are one entity less often in a larger index: with twice the entities and as many records in each, half as often, one bit. The measure gives +1.13 bits at 50%, +1.97 at 30% and +3.30 at 10%. Probabilities are then too confident: pairs given 0.96 are true 91.3%, 88.5% and 81.4% of the time, against 95.3%.
- **On `historical_50k` the F1 at 0.9 rises while this happens**, 0.872 at 10% of the entities against 0.834. That is not a better fit: a prior too high amounts to a lower threshold, which gains recall there and costs precision, 97.2% against 99.2%.
- **The counts must follow the index.** Frozen, they move the bits of a pair far more than frozen weights do, 2.2 to 8.5 bits against 0.3 to 1.6 on `historical_50k` for samples of 10% to 50%, and with new entities they lower the best F1 too, from 0.881 to 0.861 at 10%.
- **A few hundred records are not enough.** On `febrl3`, 262 records at random hold few pairs of one entity: some levels are hardly seen, and one pair in twenty moves by 13 bits or more, the one row where frozen weights cost more than frozen counts. The records are clean enough for F1 to stay at 0.995.

## Decisions

- **Keep `m`, `u` and the prior as fitted, and count values over the records the index holds now.** Counts are not saved: a snapshot holds the records they come from.
- **Never fit again silently.** Weights stay until the next `fit`.
- **Warn when the index holds more than twice, or less than half, the records of the fit.** It is the point where growth by new entities has moved the prior by about one bit, and where pairs given 0.96 are true four points less often than after a fresh fit. A table that grows with records of known entities moves much less: the warning is then early. The engine cannot tell the two apart without labels.

## Limits

- **Two datasets, both synthetic**, and only `historical_50k` is hard enough to tell the variants apart. Records whose nature changes, such as a new source with other habits, were not measured: only growth was.
- **Growth only.** The other direction, an index that shrinks to less than half, takes the same limit by symmetry.
- **The limit of two is a reading of these tables**, not an optimum. It chooses when to warn, and no result depends on it.
- **No timing is claimed.** `indicative_seconds` in the results was taken on a loaded machine.

## Reproduce

Every number is in [results.json](results.json). With the datasets of the [record benchmark](../../records/README.md#reproduce) in `$DATA`:

```bash
for d in historical_50k febrl3; do
  cargo run --release -p univo-engine --example weights_stability -- \
    --cache $DATA --dataset $d --output /tmp/weights-$d.json
done
python benchmarks/spikes/weights-stability/tables.py \
  /tmp/weights-historical_50k.json /tmp/weights-febrl3.json \
  --output benchmarks/spikes/weights-stability/results.json
```
