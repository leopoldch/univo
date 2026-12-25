# Entities

`Finder.resolve` goes from pairs to **proposed entities**: records that, by the pairs found, are probably one person, product or company. It is for a table with several records per entity, some of them incomplete, where [groups](groups.md) are too strict and following every pair is too loose.

```python
from univo import Finder, Schema, Text

people = [
    {"id": 1, "name": "Ada Lovelace", "born": "1815-12-10", "city": "London"},
    {"id": 2, "name": "Ada Lovelase", "born": "1815-12-10", "city": None},
    {"id": 3, "name": "Alan Turing", "born": "1912-06-23", "city": "London"},
]
schema = Schema(id_field="id", fields={"name": Text(), "born": Text(), "city": Text()})
result = Finder(schema=schema).resolve(people)
for entity in result.entities:
    print(entity.members, entity.completeness, entity.min_probability)
for match in result.split:
    print("not followed:", match.left_id, match.right_id, match.probability)
```

Three records are far too few to learn weights from: the example shows the calls, not a result to expect.

## What an entity is, and is not

A **link** is a pair of records that the [learned weights](../reference/scoring.md#learned-weights) give at least `min_probability`. An entity is a set of two records or more, each in one entity at most, that keeps these promises:

- **In one piece.** Its links connect all its records.
- **Mostly supported.** At least `min_completeness` of its pairs are links.
- **No contradiction.** No two of its records have a veto, whatever a third one says, and all are in one partition.
- **Bounded.** At most `max_entity_size` records.

What it does not promise:

- **It is not a proof of identity.** It is a proposal to review. Univo never merges or deletes a record.
- **Not every pair inside is a link.** With the default of 0.3, up to 70% of the pairs of an entity can be below the minimum probability, or never compared. When every pair must qualify, use `group`, or `min_completeness=1`.
- **`min_probability` of an entity is not the probability that the entity is right.** It is that of its weakest link.
- **It is not stable under additions.** Other records change the learned weights and the links, so the entities. They have no identifier.

## Why not follow every link

Following every link, records joined by any chain are one entity: a transitive closure. One wrong link then joins two entities whole. With two entities of ten records, every true pair found and one wrong pair between them, the pairs are 98.9% right and the closure 47.4%: it adds a hundred wrong pairs. `resolve` reads the ninety-nine pairs across that are not links, and keeps the two apart.

## How entities are built

1. **Links are found** as by `find(min_probability=...)`, all of them, at most `max_pairs`.
2. **They are ordered.** A link is corroborated when its two records are both linked to a third, or when one of them has no other link. Corroborated links come first, then the others, each heaviest first, then by input position.
3. **Cores.** Two groups of records become one when every pair across them is a link.
4. **Joins.** Two groups become one when at least `min_completeness` of the pairs across them are links.
5. **Places.** Each record goes to the group it has the most links with, when that is more than in its own and enough of that group, and when its own group stays in one piece and as complete without it.

**A missing pair** was below the minimum probability, or never a candidate: `resolve` does not know which. It counts as one pair without support. It lowers the share of links and forbids nothing by itself, because two incomplete records of one entity often have nothing to compare. **A veto** forbids: two groups with a veto across them never join, even through a record that contradicts neither.

## Read the result

| | Says |
| --- | --- |
| `entity.completeness` | Share of its pairs that are links. Look first at large entities where it is low. |
| `entity.min_probability` | The probability of its weakest link. |
| `split_pairs`, `split` | The links not followed: their records ended in different entities, or in none. All are counted, and the `limit` most certain are returned as matches, with their evidence. A warning says so. |

A link in `split` is a wrong pair that was stopped, or a true one that lacked support: the records decide, not the figure.

## Limits

- **It learns from the records**, as `find(min_probability=...)` does, and needs the same: several fields and a few hundred records at least.
- **Small entities are less protected.** With the default share, one wrong link is not enough to join two entities of two records or more, but it can add a lone record to an entity of up to three. A record linked by mistake to two records of a small entity can join it too.
- **Entities above `max_entity_size` are cut in several**, for instance a thousand copies of one record. `split_pairs` then grows: raise the limit.
- **Order.** Links are read in one fixed order. The same input gives the same entities, whatever the number of threads; another order of the records can change ties.
- **`max_pairs`** bounds the links held in memory. Above it, `ResourceLimitError` (`limit.entity_pairs`) is raised: `n` copies of one record are already `n(n-1)/2` links. The scan budgets of `find` apply too.
- **A bounded or approximate search can miss links**, which leaves records apart, and can lower the completeness that would have joined them. `search_profile`, `candidate_truncated` and `warnings` say so.

## Cost

Over the pairs `find` reads anyway, each link is read a few times and moved only when its group is folded into a larger one: near-linear in the links. A veto is checked on the pairs of two groups about to join, at most `max_entity_size` for each record that joins.

## What was measured

On the test half of `historical_50k`, synthetic persons with about ten records each, `resolve` with its defaults gives an entity F1 of **0.939**, against 0.922 for a closure at its best threshold and 0.713 for `group`. With 100 wrong pairs added at the highest weight, it falls to 0.938 and the closure to 0.873. The strategies compared, the settings and the limits are in the [spike](../../benchmarks/spikes/entity-resolution/results.md), and the measure of the API in the [record benchmark](../../benchmarks/records/README.md).
