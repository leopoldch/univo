# Groups

The basic result of Univo is a pair: two records and the evidence that they match. Groups are an optional view on top of pairs. By score, they are **never presented as entities**: similarity is not transitive, so A close to B and B close to C does not make A close to C. With `min_probability`, they are [proposed as entities](#entities), to review.

```python
from univo import Finder, Schema, Text

finder = Finder(schema=Schema(fields={"name": Text()}, id_field="id"))
groups = finder.group(
    [
        {"id": 1, "name": "Acme Corporation"},
        {"id": 2, "name": "ACME corporation"},
        {"id": 3, "name": "Acme Corporatoin"},
        {"id": 4, "name": "Globex"},
    ]
)
assert groups.exact == ((1, 2),)  # equal after normalization
assert [group.members for group in groups.groups] == [(1, 2, 3)]
```

`Finder.group(records, *, min_score=0.8, max_group_size=100, max_pairs=1_000_000, max_entries=None, exhaustive=False, min_probability=None)` groups a temporary dataset, like `find`, without storing it.

## Two kinds of groups

| Field | Contents | Why it is sound |
| --- | --- | --- |
| `exact` | Records equal on every selected field after normalization (Unicode form, case, hostname dot, key order) | Equality is transitive |
| `groups` | Conservative groups: every pair of members reaches `min_score` without a veto, at most `max_group_size` records | No pair inside a group is assumed: each one was scored |

An exact group is also a conservative group when its members, which all score alike, reach `min_score` together. Their score is computed, not assumed: two identical semantic vectors can have a cosine just below 1, so at `min_score=1` such a group stays an exact group only, as `find` would refuse the pair. Partitions and vetoes apply as everywhere: records of different partitions, or contradicting on a discriminant field, are never grouped.

Each `Group` holds its `members`, in input order, and `min_score`, the lowest score among its pairs.

## How conservative groups are built

1. **Exact groups are formed first.** Records with the same normalized fields score alike against any other record, so each exact group then counts as a single node. A thousand identical records cost one search, not half a million pairs. Records without exact evidence (blank or missing selected values) are never exact matches; they are left alone at once, without scanning the other blank records.
2. **Qualifying pairs are collected:** pairs between nodes that reach `min_score` without a veto, through the same search as `find`.
3. **Pairs are taken by descending score, then input position.** Two nodes or groups are joined only if *every* pair across them qualifies and the result stays within `max_group_size`.

Consequences, to know before relying on groups:
- **Chains stay open.** If A–B and B–C qualify but A–C does not, B joins whichever partner comes first in the order above, and the other stays apart.
- **Order matters.** Another order could group differently; the order used is deterministic, so the same input always gives the same groups.
- **Split pairs.** `split_pairs` counts qualifying pairs whose records ended in different groups or in none, and a warning says so. Use `find` to see those pairs.
- **Cost.** Checking a join costs one lookup per pair across the two sides, `O(g²)` for a group of `g` records; `max_group_size` bounds it.

## Entities

*New after 1.0.2.*

`group(records, min_probability=0.9)` weighs pairs as `find(min_probability=...)` does ([learned weights](../reference/scoring.md#learned-weights)) and proposes entities. Neither rule above suits them:

- **Every pair must qualify** breaks an entity whose records share too little: one has no birth date, another no postcode, and a third links them.
- **Closing the pairs transitively**, the usual way, lets one wrong pair join two persons, then a third.

So pairs reaching the minimum are taken heaviest first, and one joins the groups of its records when:

1. **the pairs across the two groups are likely enough:** their probabilities, all computed, those below the minimum included, are 0.2 or more on average, or the minimum itself when it is lower. Two records that share no field count as unlikely;
2. **no pair across them is vetoed**, a rule that chained pairs would not respect;
3. **the group stays within `max_group_size`.**

`Group.probability` is the mean over the pairs of the group, and `min_score` the lowest score among those that have one. `split_pairs` counts the pairs refused. The order is that of the report of `find`, so the same records give the same groups on any number of threads.

**Why 0.2.** Chosen on the validation half of `historical_50k` and on 100,000 synthetic persons. F1 on the pairs inside the groups:

| Rule, at a minimum of | 0.5 | 0.9 | 0.99 | 0.5, synthetic | 0.9, synthetic | 0.99, synthetic |
| --- | --- | --- | --- | --- | --- | --- |
| Closed transitively | 0.539 | 0.883 | 0.909 | 0.966 | 0.987 | 0.994 |
| Every pair qualifies | 0.694 | 0.629 | 0.555 | 0.975 | 0.982 | 0.978 |
| Mean of at least 0.1 | 0.946 | 0.936 | 0.909 | 0.966 | 0.987 | 0.994 |
| **Mean of at least 0.2** | 0.943 | 0.931 | 0.905 | 0.970 | 0.988 | 0.994 |
| Mean of at least 0.5 | 0.894 | 0.891 | 0.872 | 0.978 | 0.989 | 0.992 |

These runs were made while designing the rule, and are not published with the benchmarks. Closing the pairs needs the right minimum, which takes labels to find: at 0.5, one group held 530 records. With the mean, the choice of the minimum matters much less. 0.1 is a little better on the noisy persons, 0.2 on the others.

**Measured.** On the test half of `historical_50k`, F1 0.947, against 0.922 for the same pairs closed at their best minimum ([record benchmark](../../benchmarks/records/README.md#results)). On a million synthetic persons, at 0.99, 11.9 s and 1.9 GiB for the whole report, about the time of `find`, and F1 0.988 (two runs, not published).

**Cost.** Two groups are compared pair by pair. What is across two groups refused to each other is kept: when one grows, only its new records are compared, so that each pair of records is read once. This grows with `max_group_size` where many records are ambiguous. Unlike by score, exact duplicates are not one node: each of their pairs counts in `max_pairs`.

**Very common records.** A value weighs less the more records hold it, so when a large share of a table is one repeated record, its copies may not reach the minimum. `exact` always lists them.

## Limits and report

- `max_pairs` bounds the qualifying pairs held in memory: pairs are folded into the pair graph as each search finds them, without keeping explanations, so memory stays within the budget and the error comes as soon as it is exceeded. Above it, `ResourceLimitError` (`limit.group_pairs`) is raised. Raise `min_score`, partition the records, or raise the limit.
- The scan budgets of `find` apply before any scoring: `max_exhaustive_pairs` with `exhaustive=True`, and otherwise `max_semantic_comparisons` for semantic fields, with either `retrieval`.
- `search_profile`, `candidate_truncated` and `warnings` say whether the underlying search was exhaustive, bounded or approximate. With a bounded or approximate search, a missing pair keeps records apart, so groups are only ever *smaller*, never wrongly joined.
- `qualifying_pairs`, `split_pairs`, `candidates` and `processed` describe the work done.

Groups never merge or change records: they only propose what to review together.

## Merged records

*New after 1.0.2.*

`Finder.merge` is a separate, explicit step: it reads the groups you give it and returns new records, with the members that hold each value and the values left out. It writes nothing.

**Why the most common value, then the closest to the others.** In Febrl 3, a synthetic reference set, each altered copy comes from a known original. The original was left out, and each rule had to find its values again from the true groups of two to five copies. Share of the values found ([record_merge.py](../../benchmarks/records/record_merge.py), rules chosen on the validation half):

| Rule | Validation half | Test half |
| --- | --- | --- |
| **Most common, on a tie the closest to all (default)** | 89.1% | 89.7% |
| GoldenMatch 3.28.0, majority vote | 87.3% | 88.1% |
| First | 77.4% | 78.7% |
| Longest | 73.7% | 74.3% |
| GoldenMatch 3.28.0, most complete (its default) | 73.7% | 74.3% |

A majority alone keeps the first of the values that tie, as GoldenMatch does. With only two values nothing tells them apart, and the first one is kept.

**Limits.** Each field is chosen alone, so a merged address can mix two addresses when its parts are separate fields. Values are not cleaned: a format that most members share wins over a better one.

**Cost.** 100,000 groups of three persons with six fields take 1.8 s, against 1.4 s for GoldenMatch's majority vote with its provenance (Ryzen 7 5800X3D, best of three; not published). Comparing the texts that tie grows with the square of their number in a group.

## Cost

`group` runs the searches of `find`, one per record minus exact duplicates, then joins pairs. On the reference machine (Apple M2, one thread), synthetic company names in one partition, one record in ten a near-duplicate, `min_score=0.8`:

| Records | `group` | `find` | Groups | Qualifying pairs | Split pairs |
| --- | --- | --- | --- | --- | --- |
| 10,000 | 2.6 s | 2.6 s | 1,007 | 1,012 | 5 |
| 20,000 | 10.3 s | 11.0 s | 2,041 | 2,062 | 13 |

Both grow faster than linearly in one partition, because every record is searched against the others; partitions and higher thresholds reduce the work. Each pair is scanned once and the searches run on the `threads` budget, with the same groups: see [performance](../development/performance.md#parallel-all-pairs-reports).
