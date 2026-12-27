# Labels

*New after 1.0.2.*

[Learned weights](../reference/scoring.md#learned-weights) come from the records alone. When someone can say of a few pairs whether they are one entity, `labels` correct those weights, and `suggest` picks the pairs whose answers teach the most. Without labels, nothing changes: weights, pairs and probabilities are the same to the last bit.

```python
from univo import Finder, Schema, Text

records = [
    {"id": 1, "name": "Ada Lovelace", "born": "1815-12-10"},
    {"id": 2, "name": "Ada Lovelase", "born": "1815-12-10"},
    {"id": 3, "name": "Alan Turing", "born": "1912-06-23"},
    {"id": 4, "name": "Alan Turing", "born": "1921-06-23"},
]
finder = Finder(schema=Schema(id_field="id", fields={"name": Text(), "born": Text()}))

labels = [(1, 2, True)]
for asked in finder.suggest(records, limit=5, labels=labels).matches:
    same = asked.left_id == 3 and asked.right_id == 4  # ask a person here
    labels.append((asked.left_id, asked.right_id, same))
groups = finder.group(records, min_probability=0.5, labels=labels)
```

Labels are plain tuples, `(left_id, right_id, same)`: store them wherever you like and give them again with tomorrow's records. The Finder keeps none. That needs an `id_field`: without one, IDs are positions, which change when a row is added or removed.

## What a label changes

Labels **correct the weights, they do not decide**. A pair answered "no" may still be returned when its fields say the same thing as those of true pairs: the weights know levels of similarity, not pairs. Filter the report by your answers if they must hold.

Each level of each field, and the prior, receives a correction, in bits:

- **The corrections make the answers most likely while staying small.** This is a logistic regression with a normal prior around no correction, of standard deviation 1 for a level (about 1.4 bits) and 2 for the prior (about 3 bits), in natural units. A level that no labelled pair shows keeps its weight.
- **It starts from what the records taught.** Ten answers are far too few to learn weights from nothing, and enough to correct them.
- **Two fields that say the same thing are seen.** The learned weights count both; pairs that agree on them and are answered "no" lower both.
- **How common a value is still counts.** The correction of an equal value adds to its weight by frequency.
- **A difference never becomes evidence for one entity.** Its weight is raised to 0 at most, and the other corrections are sought with that limit. Otherwise pairs that agree on nothing would have to be read.

The corrected weights are ordinary weights: `Report.weights` shows them, and the search by value loses no pair with them, which a test checks against reading everything.

**Labels must not be chosen by their answer.** Known duplicates alone, all "yes", teach that pairs are one entity more often than they are, and precision falls. Ten labels or more that all say "yes" give a warning. All "no" gives none, since the first questions of `suggest` may well get that answer. Pairs labelled as one entity of which more than half had less than one chance in a thousand, by the weights before labels, give a warning too: such labels are usually those of other records.

A label is left out, and counted in a warning, when a record is absent, or when the two are of different partitions or vetoed. Two answers that contradict each other are refused, with their positions.

## Which pairs are suggested

The candidates are those the weights are learned from, of at most 1,024 records: the cost does not grow with the pairs of the table. Those already labelled are left out, and the others are ordered by how far their probability is from one half, in natural units of log-odds. One unit is added for each earlier pair that shows the same levels, so a batch does not ask the same question ten times.

On synthetic persons with six fields (Ryzen 7 5800X3D, two calls each), a suggestion takes 0.76 s among 100,000 records and 3.4 s among 1,000,000, and with 20 true answers `find(min_probability=0.99)` keeps its F1 (0.982 at 1,000,000) with more precision, 0.999 instead of 0.993. Not published.

A suggested pair is a question, not a match, and suggested pairs are not a sample of anything: their share of "yes" says nothing about the precision of a report.

## How it was chosen

On the validation half of three datasets of the [record benchmark](../../benchmarks/records/README.md), simulated offline from the pairs of one report, with true answers. F1 on pairs at a probability of 0.5, mean of 4 draws:

| Suggestion, one at a time | Chicago: 0, 10, 40 answers | Restaurants | `historical_50k` |
| --- | --- | --- | --- |
| At random | 0.837, 0.834, 0.840 | 0.667, 0.738, 0.827 | 0.866, 0.866, 0.874 |
| **Closest to one half** | 0.837, 0.905, 0.913 | 0.667, 0.780, 0.872 | 0.866, 0.874, 0.879 |
| Largest variance of the correction | 0.837, 0.878, 0.903 | 0.667, 0.786, 0.872 | 0.866, 0.870, 0.876 |

The size of the corrections was chosen with the library, on the same halves, by the F1 of the pairs inside the groups at a minimum of 0.5, five answers at a time, means of 2 to 4 orders of the records:

| Deviation of a level | Chicago: 0, 10, 20, 80 answers | Restaurants | `historical_50k` |
| --- | --- | --- | --- |
| 1.5 | 0.889, 0.911, 0.914, 0.918 | 0.667, 0.790, 0.876, 0.882 | 0.943, 0.940, 0.933, 0.942 |
| **1** | 0.889, 0.913, 0.910, 0.918 | 0.667, 0.780, 0.795, 0.872 | 0.943, 0.948, 0.947, 0.945 |

Larger corrections learn faster on the small dataset, and make the groups of `historical_50k` worse than without any answer. The smaller ones do not. These runs are not published.

These tables predate [held words](../reference/scoring.md#held-words), which raise the figures of Chicago and of restaurants without answers, and hardly move those of `historical_50k`.

Measured afterwards with the library, against Dedupe, on the other half: [record benchmark](../../benchmarks/records/README.md#answers-from-a-person).

## Limits

- **Levels, not similarities.** A field has four levels. When two texts of one entity are often below 0.7 alike, and neither [holds the words of the other](../reference/scoring.md#held-words), no answer can tell them from two different ones.
- **The missing values of a field are not corrected**: they still weigh nothing.
- **Not for scores.** Labels need `min_probability`. Choose a `min_score` on labelled pairs yourself.
