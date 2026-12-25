"""Spike: from pairs weighted by probability to proposed entities.

`find(min_probability=...)` returns pairs. A deduplicated table needs
entities, and the record benchmark builds them by closing the pairs
transitively, where one wrong pair joins two entities whole. This prototype
compares ways to go from Univo's own pairs to entities, on the deduplication
datasets of `benchmarks/records`. A link is a pair returned with at least the
lowest probability asked:

- **closure**: records joined by any chain of links, as the benchmark does;
- **cliques**: every pair of a group is a link, as `group` builds its groups;
- **bridges**: closure without the links that nothing corroborates;
- **share**: groups joined only when enough of the pairs across them are
  links, corroborated links first, each record then placed where it has the
  most links;
- **evidence**: groups joined when the bits across them sum in favour, a
  pair that was never returned counting against.

A pair that `find` did not return is below the lowest probability asked or
was never a candidate. Each strategy reads that absence its own way; see
`results.md`.

The pairs are those of `record_pairs_univo.py --probability`. Settings are
chosen on the validation half and the test half is measured once with them.
Wrong pairs are then added at the highest weight of the half, to see what
each strategy makes of them: pairs of records of different entities taken at
random, then records tied to two records of another entity.

    python -I benchmarks/spikes/entity-resolution/entity_resolution.py \
        --cache /tmp/records-data --pairs /tmp/records-pairs \
        --output benchmarks/spikes/entity-resolution/results.json
"""

from __future__ import annotations

import argparse
import json
import math
import random
import sys
from collections import Counter, defaultdict
from collections.abc import Callable, Iterable
from dataclasses import dataclass
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "records"))
from record_datasets import HALVES, load, pair
from record_quality import best_groups, grouped

Link = tuple[int, int, float]
Labels = list[int]
Setting = dict[str, float]

DATASETS = ("febrl3", "historical_50k")
# Lowest probabilities tried for a pair to be a link.
PROBABILITIES = (0.05, 0.1, 0.2, 0.3, 0.5, 0.7, 0.8, 0.9, 0.95, 0.98, 0.99, 0.995, 0.999, 0.9999)
# Shares of the pairs across two groups that must be links to join them.
SHARES = (0.1, 0.15, 0.2, 0.25, 0.3, 0.4, 0.5, 0.6, 0.8)
# Bits a pair may weigh either way, and bits an absent pair counts against.
CLIPS = (5.0, 10.0, 20.0)
ABSENT = (0.5, 1.0, 2.0, 4.0, 8.0)
# Largest group of every strategy but the closures, as in `group`.
MAX_SIZE = 100
# Passes in which records are placed where they have the most links.
MAX_PASSES = 16
# The settings proposed as defaults, fixed on the validation halves before
# the test halves were read.
PROPOSED: Setting = {"min_probability": 0.5, "share": 0.3}
WRONG = (1, 10, 100)
DRAWS = 5
# Records of another entity a wrongly tied record is tied to.
TIES = 2


@dataclass
class Half:
    """The pairs of one half, heaviest first, and its true entities."""

    records: int
    pairs: list[Link]
    prior: float
    entity: list[str]
    true_pairs: int

    def links(self, probability: float, pairs: list[Link] | None = None) -> list[Link]:
        """The pairs given at least `probability`, in the order of `pairs`."""
        needed = math.log2(probability / (1.0 - probability)) - self.prior
        return [link for link in (self.pairs if pairs is None else pairs) if link[2] >= needed]


def ordered(pairs: Iterable[Link]) -> list[Link]:
    """Heaviest first, then by records: the order every strategy reads."""
    return sorted(pairs, key=lambda link: (-link[2], link[0], link[1]))


def measure(labels: Labels, links: list[Link], half: Half) -> dict[str, float]:
    """Precision and recall of the pairs inside the groups, as `record_quality`
    measures them, and the links whose records ended in different groups."""
    groups: dict[int, list[int]] = defaultdict(list)
    for record, label in enumerate(labels):
        groups[label].append(record)
    pairs = sum(len(group) * (len(group) - 1) // 2 for group in groups.values())
    correct = sum(
        count * (count - 1) // 2
        for group in groups.values()
        for count in Counter(half.entity[record] for record in group).values()
    )
    precision = correct / pairs if pairs else 1.0
    recall = correct / half.true_pairs
    return {
        "pairs": pairs,
        "false_pairs": pairs - correct,
        "precision": precision,
        "recall": recall,
        "f1": 2 * precision * recall / (precision + recall) if correct else 0.0,
        "largest_group": max(len(group) for group in groups.values()),
        "groups": sum(len(group) > 1 for group in groups.values()),
        "links": len(links),
        "unfollowed": sum(labels[left] != labels[right] for left, right, _ in links),
    }


def components(records: int, links: Iterable[Link]) -> Labels:
    parent = list(range(records))

    def root(node: int) -> int:
        while parent[node] != node:
            parent[node] = node = parent[parent[node]]
        return node

    for left, right, _ in links:
        a, b = root(left), root(right)
        if a != b:
            parent[max(a, b)] = min(a, b)
    return [root(node) for node in range(records)]


def closure(records: int, links: list[Link]) -> Labels:
    """Records joined by any chain of links. An absent pair says nothing."""
    return components(records, links)


def corroborated(records: int, links: list[Link]) -> tuple[list[Link], list[Link]]:
    """The links that something corroborates, and the others, each in the
    order of `links`. A link is corroborated when its two records are both
    linked to a third, or when one of them has no other link: a link between
    two records that each have other links, none in common, is not."""
    neighbours: list[set[int]] = [set() for _ in range(records)]
    for left, right, _ in links:
        neighbours[left].add(right)
        neighbours[right].add(left)
    backed: list[Link] = []
    alone: list[Link] = []
    for link in links:
        few, many = sorted((neighbours[link[0]], neighbours[link[1]]), key=len)
        (backed if len(few) == 1 or not few.isdisjoint(many) else alone).append(link)
    return backed, alone


def bridges(records: int, links: list[Link]) -> Labels:
    """Closure over the corroborated links only."""
    return components(records, corroborated(records, links)[0])


class Groups:
    """Groups of records with, for each, its links to every other group."""

    def __init__(self, records: int, links: list[Link]) -> None:
        self.label = list(range(records))
        self.size = [1] * records
        self.members: dict[int, list[int]] = {}
        self.across: list[dict[int, int]] = [{} for _ in range(records)]
        for left, right, _ in links:
            self.across[left][right] = 1
            self.across[right][left] = 1

    def join(self, first: int, second: int) -> None:
        # The group with fewer neighbours is folded into the other.
        kept, gone = (
            (first, second)
            if len(self.across[first]) >= len(self.across[second])
            else (second, first)
        )
        into, out = self.across[kept], self.across[gone]
        into.pop(gone, None)
        out.pop(kept, None)
        for other, count in out.items():
            there = self.across[other]
            del there[gone]
            there[kept] = into[other] = into.get(other, 0) + count
        self.across[gone] = {}
        moved = self.members.pop(gone, [gone])
        for record in moved:
            self.label[record] = kept
        self.members.setdefault(kept, [kept]).extend(moved)
        self.size[kept] += self.size[gone]
        self.size[gone] = 0

    def read(self, links: list[Link], share: float) -> None:
        """Joins the groups of each link, in order, when at least `share` of
        the pairs across them are links."""
        for left, right, _ in links:
            a, b = self.label[left], self.label[right]
            if a == b or self.size[a] + self.size[b] > MAX_SIZE:
                continue
            if self.across[a].get(b, 0) >= share * (self.size[a] * self.size[b]):
                self.join(a, b)


def placed(records: int, links: list[Link], labels: Labels, share: float) -> Labels:
    """Each record goes to the group it has the most links with, when that is
    more than at home and at least `share` of that group, and when its own
    group stays in one piece and as complete without it."""
    first: dict[int, int] = {}
    for record, group in enumerate(labels):
        first.setdefault(group, record)
    # A group is named after its first record from here on.
    label = [first[group] for group in labels]
    members: dict[int, set[int]] = defaultdict(set)
    for record, group in enumerate(label):
        members[group].add(record)
    inside = Counter(label[left] for left, right, _ in links if label[left] == label[right])
    neighbours: list[list[int]] = [[] for _ in range(records)]
    for left, right, _ in links:
        neighbours[left].append(right)
        neighbours[right].append(left)

    def holds_without(record: int, group: int, lost: int) -> bool:
        rest = members[group] - {record}
        if len(rest) < 2:
            return True
        if inside[group] - lost < share * (len(rest) * (len(rest) - 1) // 2):
            return False
        seen = {min(rest)}
        reached = [min(rest)]
        while reached:
            for other in neighbours[reached.pop()]:
                if other in rest and other not in seen:
                    seen.add(other)
                    reached.append(other)
        return len(seen) == len(rest)

    for _ in range(MAX_PASSES):
        moved = False
        for record in range(records):
            if not neighbours[record]:
                continue
            counts = Counter(label[other] for other in neighbours[record])
            home = label[record]
            at_home = counts.get(home, 0)
            best, most = home, at_home
            for group in sorted(counts):
                count, size = counts[group], len(members[group])
                if group != home and count > most and count >= share * size and size < MAX_SIZE:
                    best, most = group, count
            if best == home or not holds_without(record, home, at_home):
                continue
            members[home].discard(record)
            members[best].add(record)
            inside[home] -= at_home
            inside[best] += most
            label[record] = best
            moved = True
        if not moved:
            break
    return label


def shared(
    records: int,
    links: list[Link],
    share: float,
    *,
    order: bool = True,
    cores: bool = True,
    places: bool = True,
) -> Labels:
    """Entities by the share of links across groups.

    1. Order: corroborated links are read first, then the others, each
       heaviest first.
    2. Cores: two groups become one when every pair across them is a link,
       as `group` builds its groups.
    3. Joins: two groups become one when at least `share` of the pairs
       across them are links.
    4. Places: each record goes to the group it has the most links with.

    An absent pair is one pair without support: it lowers the share, and
    forbids nothing by itself. Every group ends connected by its links, with
    at least `share` of its pairs being links.
    """
    backed, alone = corroborated(records, links) if order else (links, [])
    groups = Groups(records, links)
    for level in (1.0, share) if cores else (share,):
        groups.read(backed, level)
        groups.read(alone, level)
    return placed(records, links, groups.label, share) if places else groups.label


def cliques(records: int, links: list[Link]) -> Labels:
    """Groups whose every pair is a link, heaviest link first, as `group`
    builds them. An absent pair forbids."""
    return shared(records, links, 1.0, order=False, places=False)


def evidence(records: int, pairs: list[Link], absent: float) -> Labels:
    """Entities by the sum of the evidence across groups.

    Each pair of `pairs` carries its evidence in bits, for or against. A pair
    across two groups that is not in `pairs` counts `absent` bits against.
    Two groups are joined, heaviest pair first, when the evidence across them
    does not sum against."""
    neighbours: list[list[tuple[int, float]]] = [[] for _ in range(records)]
    for left, right, bits in pairs:
        neighbours[left].append((right, bits))
        neighbours[right].append((left, bits))
    label = list(range(records))
    members: dict[int, list[int]] = {}
    for left, right, bits in pairs:
        a, b = label[left], label[right]
        if bits <= 0 or a == b:
            continue
        few, many = sorted((members.get(a, [left]), members.get(b, [right])), key=len)
        if len(few) + len(many) > MAX_SIZE:
            continue
        other = label[many[0]]
        across = [given for record in few for to, given in neighbours[record] if label[to] == other]
        if sum(across) - absent * (len(few) * len(many) - len(across)) < 0:
            continue
        kept = min(a, b)
        joined = members.pop(a, [left]) + members.pop(b, [right])
        for record in joined:
            label[record] = kept
        members[kept] = joined
    return label


def wrong_pairs(half: Half, count: int, seed: int) -> list[Link]:
    """`count` pairs of records of different entities that were not returned,
    drawn with `seed`, at the highest weight of the half."""
    drawn = random.Random(seed)
    present = {(left, right) for left, right, _ in half.pairs}
    heaviest = half.pairs[0][2]
    added: list[Link] = []
    while len(added) < count:
        left, right = sorted((drawn.randrange(half.records), drawn.randrange(half.records)))
        if half.entity[left] != half.entity[right] and (left, right) not in present:
            present.add((left, right))
            added.append((left, right, heaviest))
    return added


def wrong_ties(half: Half, count: int, seed: int) -> list[Link]:
    """`count` records each tied to `TIES` records of another entity, drawn
    with `seed`, at the highest weight of the half: what a record that looks
    like another entity gives."""
    drawn = random.Random(seed)
    members: dict[str, list[int]] = defaultdict(list)
    for record, entity in enumerate(half.entity):
        members[entity].append(record)
    large = sorted(entity for entity, records in members.items() if len(records) >= TIES)
    present = {(left, right) for left, right, _ in half.pairs}
    heaviest = half.pairs[0][2]
    added: list[Link] = []
    tied = 0
    while tied < count:
        record, entity = drawn.randrange(half.records), drawn.choice(large)
        others = drawn.sample(members[entity], TIES)
        keys = [(min(record, other), max(record, other)) for other in others]
        if entity == half.entity[record] or any(key in present for key in keys):
            continue
        present.update(keys)
        added += [(left, right, heaviest) for left, right in keys]
        tied += 1
    return added


Build = Callable[[Half, list[Link], Setting], tuple[Labels, list[Link]]]


@dataclass
class Strategy:
    """A way to build entities and the settings tried for it, loosest first."""

    name: str
    settings: list[Setting]
    build: Build


def by_links(build: Callable[[int, list[Link]], Labels]) -> Build:
    def run(half: Half, pairs: list[Link], setting: Setting) -> tuple[Labels, list[Link]]:
        links = half.links(setting["min_probability"], pairs)
        return build(half.records, links), links

    return run


def by_share(order: bool = True, cores: bool = True, places: bool = True) -> Build:
    def run(half: Half, pairs: list[Link], setting: Setting) -> tuple[Labels, list[Link]]:
        links = half.links(setting["min_probability"], pairs)
        labels = shared(
            half.records, links, setting["share"], order=order, cores=cores, places=places
        )
        return labels, links

    return run


def by_evidence(half: Half, pairs: list[Link], setting: Setting) -> tuple[Labels, list[Link]]:
    clip = setting["clip"]
    weighed = [
        (left, right, max(-clip, min(clip, weight + half.prior))) for left, right, weight in pairs
    ]
    # The pairs more likely than not are those a reader expects to be followed.
    return evidence(half.records, weighed, setting["absent"]), half.links(0.5, pairs)


THRESHOLDS: list[Setting] = [{"min_probability": probability} for probability in PROBABILITIES]
STRATEGIES = [
    Strategy("closure", THRESHOLDS, by_links(closure)),
    Strategy("cliques", THRESHOLDS, by_links(cliques)),
    Strategy("bridges", THRESHOLDS, by_links(bridges)),
    Strategy(
        "share",
        [
            {"min_probability": probability, "share": share}
            for probability in PROBABILITIES
            for share in SHARES
        ],
        by_share(),
    ),
    Strategy(
        "evidence",
        [{"clip": clip, "absent": absent} for clip in CLIPS for absent in ABSENT],
        by_evidence,
    ),
]
# The proposed settings, then `share` without each of its steps in turn.
PROPOSALS = {
    "share, proposed": by_share(),
    "share, proposed, links by weight only": by_share(order=False),
    "share, proposed, without cores": by_share(cores=False),
    "share, proposed, without places": by_share(places=False),
}
WRONG_KINDS = {"wrong_pairs": wrong_pairs, "wrong_ties": wrong_ties}


def with_wrong(
    build: Build,
    half: Half,
    setting: Setting,
    clean: dict[str, float],
    add: Callable[[Half, int, int], list[Link]],
) -> dict[str, dict[str, float]]:
    """What `build` makes of the half with wrong pairs added, over the draws."""
    out = {}
    for count in WRONG:
        runs = []
        for draw in range(DRAWS):
            pairs = ordered(half.pairs + add(half, count, 1000 * count + draw))
            runs.append(measure(*build(half, pairs, setting), half))
        out[str(count)] = {
            "f1_mean": sum(run["f1"] for run in runs) / DRAWS,
            "f1_lowest": min(run["f1"] for run in runs),
            "precision_mean": sum(run["precision"] for run in runs) / DRAWS,
            "recall_mean": sum(run["recall"] for run in runs) / DRAWS,
            "largest_group": max(run["largest_group"] for run in runs),
            # False pairs each wrong pair, or each wrongly tied record, adds.
            "false_pairs_each": sum(run["false_pairs"] - clean["false_pairs"] for run in runs)
            / (DRAWS * count),
        }
    return out


def at(build: Build, half: Half, setting: Setting) -> dict[str, Any]:
    clean = measure(*build(half, half.pairs, setting), half)
    wrong = {
        kind: with_wrong(build, half, setting, clean, add) for kind, add in WRONG_KINDS.items()
    }
    return {"clean": clean, **wrong}


def halves_of(
    name: str, cache: Path, pairs: Path, test: bool
) -> tuple[str, dict[str, Half], dict[str, Any]]:
    """The halves of a dataset with the pairs of one schema: the one whose
    closure is best on validation, as the record benchmark chooses it. Also
    the benchmark's own measure with it, to tie these figures to its table.
    Without `test`, nothing of the test half is read."""
    written = json.loads((pairs / f"{name}-univo-probability.json").read_text())
    dataset = load(name, cache)
    entity = {str(record["id"]): str(record["entity"]) for record in dataset.records}
    runs = {(run["variant"], run["half"]): run for run in written["runs"]}

    def scored(variant: str, half: str) -> dict[tuple[str, str], float]:
        return {pair(left, right): bits for left, right, bits in runs[variant, half]["pairs"]}

    true_pairs = {half: len(dataset.truth_of(half)) for half in HALVES}
    ranked = []
    for variant in sorted({variant for variant, _ in runs}):
        point = best_groups(scored(variant, "validation"), entity, true_pairs["validation"])
        if point is not None:
            ranked.append((point["f1"], variant, point))
    _, variant, validation = max(ranked)
    benchmark: dict[str, Any] = {"validation": validation}
    if test:
        benchmark["test"] = grouped(
            scored(variant, "test"), entity, true_pairs["test"], validation["threshold"]
        )
    halves = {}
    for half in HALVES if test else HALVES[:1]:
        records = dataset.half(half)
        index = {str(record["id"]): position for position, record in enumerate(records)}
        links = [
            (min(index[left], index[right]), max(index[left], index[right]), float(bits))
            for left, right, bits in runs[variant, half]["pairs"]
        ]
        halves[half] = Half(
            records=len(records),
            pairs=ordered(links),
            prior=runs[variant, half]["prior"],
            entity=[str(record["entity"]) for record in records],
            true_pairs=true_pairs[half],
        )
    return variant, halves, benchmark


def ten_and_ten() -> dict[str, Any]:
    """Two entities of ten records, every true pair found, and wrong pairs
    between them: one, the heaviest of all pairs then the lightest; then one
    record tied to two records of the other entity."""
    entity = ["a"] * 10 + ["b"] * 10
    true = [
        (left, right, 30.0 - 0.01 * (left + right))
        for left in range(20)
        for right in range(left + 1, 20)
        if entity[left] == entity[right]
    ]
    cases: dict[str, list[Link]] = {
        "one wrong pair, the heaviest": [(3, 14, 60.0)],
        "one wrong pair, the lightest": [(3, 14, 20.0)],
        "one record tied to two of the other entity": [(3, 14, 60.0), (3, 17, 60.0)],
    }
    settings: dict[str, tuple[Build, Setting]] = {
        "closure": (by_links(closure), {"min_probability": 0.9}),
        "cliques": (by_links(cliques), {"min_probability": 0.9}),
        "bridges": (by_links(bridges), {"min_probability": 0.9}),
        "share": (by_share(), PROPOSED),
        "share, loosest": (by_share(), {"min_probability": 0.9, "share": SHARES[0]}),
        "evidence": (by_evidence, {"clip": 10.0, "absent": 1.0}),
    }
    out: dict[str, Any] = {}
    for case, wrong in cases.items():
        pairs = ordered([*true, *wrong])
        half = Half(records=20, pairs=pairs, prior=-10.0, entity=entity, true_pairs=90)
        before = sum(half.entity[left] == half.entity[right] for left, right, _ in pairs)
        out[case] = {"pairs": {"precision": before / len(pairs), "recall": before / 90}}
        for name, (build, setting) in settings.items():
            out[case][name] = measure(*build(half, pairs, setting), half)
    return out


def study(name: str, cache: Path, pairs: Path, test: bool) -> dict[str, Any]:
    variant, halves, benchmark = halves_of(name, cache, pairs, test)
    validation = halves["validation"]
    result: dict[str, Any] = {
        "dataset": name,
        "schema": variant,
        "records": {half: halves[half].records for half in halves},
        "true_pairs": {half: halves[half].true_pairs for half in halves},
        "pairs_returned": {half: len(halves[half].pairs) for half in halves},
        "prior": {half: halves[half].prior for half in halves},
        "record_benchmark_closure": benchmark,
        "strategies": {},
    }
    for strategy in STRATEGIES:
        grid = [
            {
                **setting,
                **measure(*strategy.build(validation, validation.pairs, setting), validation),
            }
            for setting in strategy.settings
        ]
        # The best F1 on validation; of equal ones, the first, the loosest.
        best = max(range(len(grid)), key=lambda index: (grid[index]["f1"], -index))
        setting = strategy.settings[best]
        entry: dict[str, Any] = {"chosen": setting, "validation_grid": grid}
        for half in halves:
            entry[half] = at(strategy.build, halves[half], setting)
        result["strategies"][strategy.name] = entry
        print(f"{name} {strategy.name}: {setting}", flush=True)
    for label, build in PROPOSALS.items():
        entry = {"chosen": PROPOSED}
        for half in halves:
            entry[half] = at(build, halves[half], PROPOSED)
        result["strategies"][label] = entry
        print(f"{name} {label}", flush=True)
    return result


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--cache", type=Path, required=True)
    parser.add_argument(
        "--pairs",
        type=Path,
        required=True,
        help="directory of the files of record_pairs_univo.py --probability",
    )
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument(
        "--validation-only",
        action="store_true",
        help="leave the test halves unread, as while the strategies were written",
    )
    arguments = parser.parse_args()

    results: dict[str, Any] = {
        "ten_and_ten": ten_and_ten(),
        "datasets": [
            study(name, arguments.cache, arguments.pairs, not arguments.validation_only)
            for name in DATASETS
        ],
    }
    arguments.output.write_text(json.dumps(results, indent=1) + "\n")
    for case, measures in results["ten_and_ten"].items():
        for name, point in measures.items():
            print(
                f"ten and ten, {case}, {name}: "
                f"precision {point['precision']:.1%}, recall {point['recall']:.1%}"
            )


if __name__ == "__main__":
    main()
