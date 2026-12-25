"""Spike for issue #57: can a text field tell generic words from identifying
ones better than the fixed factor of 0.8 for names with distinct words?

Reads the candidate pairs `candidates.py` wrote, with the score and the field
similarities Univo gives them today, and replaces the similarity of every
text field by one of these, on the same candidates:

- **today**: Univo's rule, recomputed here from the signals of `signals.py`
  and checked against the engine on every pair;
- **fixed rules** on signals read from the two texts alone, and on word
  rarity;
- **learned scores**: a logistic regression over Univo's own signals, then
  with the new corpus-independent ones, then with word rarity, which needs
  the document frequencies of the corpus. Its coefficients are learned on
  one corpus and judged on the others.

Every corpus keeps the protocol it is published with; thresholds and schemas
are chosen on validation and the test split is measured once.

    python -I benchmarks/spikes/word-rarity/word_rarity.py --candidates /tmp/word-rarity \
        --output benchmarks/spikes/word-rarity/results.json
"""

from __future__ import annotations

import argparse
import array
import json
import math
import multiprocessing
import random
import sys
from collections import defaultdict
from collections.abc import Callable, Iterator, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "records"))
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "comparison"))
sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "tools" / "quality"))
sys.path.insert(0, str(Path(__file__).resolve().parent))
from dedupe import greedy
from quality_metrics import ScoredPair, auc, choose_threshold, metrics
from record_datasets import Pair, pair
from record_quality import best_groups, grouped, measure, thresholds
from signals import Rarity, independent

Signals = dict[str, float]
# What replaces the similarity of a text field: its signals and its mode.
Rule = Callable[[Signals, str], float]
DISTINCT_WORDS_FACTOR = 0.8
ACRONYM_SIMILARITY = 0.9
# Univo's own signals, the new corpus-independent ones, and word rarity.
OWN = ("raw", "spelling", "acronym", "distinct")
INDEPENDENT = (
    *OWN,
    "word_overlap",
    "word_containment",
    "number_conflict",
    "number_agreement",
    "reference_conflict",
    "reference_agreement",
)
DEPENDENT = (*INDEPENDENT, "rare_overlap", "rare_containment", "own_rarity", "shared_rarity")
FAMILIES = {"own signals": OWN, "independent": INDEPENDENT, "with rarity": DEPENDENT}
RIDGE = 1.0
PROCESSES = 4
REMOVAL_THRESHOLDS = [round(step / 100, 2) for step in range(1, 101)]
DRIFT_SHARES = (0.1, 0.3)
DRIFT_SEEDS = 5


def raw(signals: Signals, mode: str) -> float:
    """The similarity of the field's mode before any rule."""
    return signals["cosine"] if mode == "semantic" else signals["lexical"]


def with_acronym(signals: Signals, similarity: float) -> float:
    return max(similarity, ACRONYM_SIMILARITY) if signals["acronym"] else similarity


def today(signals: Signals, mode: str) -> float:
    factor = DISTINCT_WORDS_FACTOR if signals["distinct"] else 1.0
    return with_acronym(signals, raw(signals, mode) * factor)


def no_rule(signals: Signals, mode: str) -> float:
    return with_acronym(signals, raw(signals, mode))


def numbers(factor: float, names: bool = True, references: bool = False) -> Rule:
    """Today's rule, and `factor` when each text holds a number the other
    does not: a number is never a spelling of another. With `names`, only
    between two names, texts that each hold a word without a digit: in a
    date or a postcode a digit may be a typo. With `references`, two names
    that share a reference, such as `pslx350h` written by two shops with
    other words, are not names with distinct words."""

    def rule(signals: Signals, mode: str) -> float:
        similarity = raw(signals, mode)
        if signals["distinct"] and not (references and signals["reference_agreement"]):
            similarity *= DISTINCT_WORDS_FACTOR
        if signals["number_conflict"] and (signals["named"] or not names):
            similarity *= factor
        return with_acronym(signals, similarity)

    return rule


def rarity_step(least: float) -> Rule:
    """The factor of distinct words only when the words that differ are
    rare: each name has one of its own with a rarity of `least` or more."""

    def rule(signals: Signals, mode: str) -> float:
        distinct = signals["distinct"] and signals["own_rarity"] >= least
        factor = DISTINCT_WORDS_FACTOR if distinct else 1.0
        return with_acronym(signals, raw(signals, mode) * factor)

    return rule


def rarity_graded(rarest: float) -> Rule:
    """A factor of distinct words that goes from 1, when a name's own words
    are in every text, to `rarest`, when each name has a word seen once."""

    def rule(signals: Signals, mode: str) -> float:
        factor = 1.0 - (1.0 - rarest) * signals["own_rarity"] if signals["distinct"] else 1.0
        return with_acronym(signals, raw(signals, mode) * factor)

    return rule


FIXED: dict[str, Rule] = {
    "today": today,
    "no rule": no_rule,
    "numbers": numbers(DISTINCT_WORDS_FACTOR),
    "numbers, factor 0.6": numbers(0.6),
    "numbers, any text": numbers(DISTINCT_WORDS_FACTOR, names=False),
    "numbers and references": numbers(DISTINCT_WORDS_FACTOR, references=True),
    "rarity, step": rarity_step(0.5),
    "rarity, graded": rarity_graded(0.6),
}
# Rules that never give more than the mode's similarity: Univo would write
# their pairs down to the lowest score asked for, and nothing under it.
LOWERING = frozenset(FIXED)


@dataclass(frozen=True)
class Learned:
    """A logistic regression over a few signals: the intercept, then one
    coefficient per feature."""

    features: tuple[str, ...]
    coefficients: tuple[float, ...]

    def __call__(self, signals: Signals, mode: str) -> float:
        total = self.coefficients[0]
        for name, weight in zip(self.features, self.coefficients[1:], strict=True):
            total += weight * feature(signals, mode, name)
        return 1.0 / (1.0 + math.exp(-max(min(total, 30.0), -30.0)))


def feature(signals: Signals, mode: str, name: str) -> float:
    if name == "raw":
        return raw(signals, mode)
    if name == "spelling":
        return signals["lexical"]
    return signals[name]


def features_of(family: Sequence[str], mode: str) -> tuple[str, ...]:
    """A lexical field's own similarity is its spelling: counted once."""
    return tuple(name for name in family if mode == "semantic" or name != "spelling")


def fit(rows: Sequence[Sequence[float]], labels: Sequence[bool]) -> tuple[float, ...]:
    """Logistic regression by Newton's method, with a ridge on every
    coefficient but the intercept."""
    size = len(rows[0]) + 1
    weights = [0.0] * size
    for _ in range(30):
        gradient = [0.0] * size
        hessian = [[0.0] * size for _ in range(size)]
        for row, label in zip(rows, labels, strict=True):
            values = (1.0, *row)
            total = sum(w * x for w, x in zip(weights, values, strict=True))
            probability = 1.0 / (1.0 + math.exp(-max(min(total, 30.0), -30.0)))
            error = probability - label
            curve = probability * (1.0 - probability)
            for i, x in enumerate(values):
                gradient[i] += error * x
                scaled = curve * x
                line = hessian[i]
                for j in range(i, size):
                    line[j] += scaled * values[j]
        for i in range(size):
            for j in range(i):
                hessian[i][j] = hessian[j][i]
        for i in range(1, size):
            gradient[i] += RIDGE * weights[i]
            hessian[i][i] += RIDGE
        step = solve(hessian, gradient)
        weights = [w - s for w, s in zip(weights, step, strict=True)]
        if max(abs(s) for s in step) < 1e-8:
            break
    return tuple(weights)


def solve(matrix: list[list[float]], vector: list[float]) -> list[float]:
    """Gaussian elimination with partial pivoting."""
    size = len(vector)
    rows = [[*line, value] for line, value in zip(matrix, vector, strict=True)]
    for column in range(size):
        pivot = max(range(column, size), key=lambda at: abs(rows[at][column]))
        rows[column], rows[pivot] = rows[pivot], rows[column]
        for at in range(column + 1, size):
            ratio = rows[at][column] / rows[column][column]
            for k in range(column, size + 1):
                rows[at][k] -= ratio * rows[column][k]
    solution = [0.0] * size
    for at in reversed(range(size)):
        rest = sum(rows[at][k] * solution[k] for k in range(at + 1, size))
        solution[at] = (rows[at][size] - rest) / rows[at][at]
    return solution


@dataclass
class Scored:
    """The pairs of one file, rescored by every rule. A pair without a score
    today has none under any rule: not a number."""

    header: dict[str, Any]
    keys: list[Pair] = field(default_factory=list)
    coverage: array.array[float] = field(default_factory=lambda: array.array("d"))
    scores: dict[str, array.array[float]] = field(default_factory=dict)
    # Field similarities compared, and those the port of today's rule gives
    # differently from the engine.
    compared: int = 0
    disagreements: int = 0

    def of(self, name: str) -> Iterator[float | None]:
        return (None if math.isnan(score) else score for score in self.scores[name])


def read(path: Path) -> tuple[dict[str, Any], Iterator[list[Any]]]:
    lines = path.open(encoding="utf-8")
    header = json.loads(next(lines))
    return header, (json.loads(line) for line in lines)


def rarities(header: dict[str, Any], share: float = 1.0, seed: int = 0) -> list[Rarity]:
    """Word rarity of each text field, over the texts of the split, or over
    a `share` of them drawn at random."""
    found = []
    for name in header["fields"]:
        texts = sorted({text[name] for text in header["texts"].values() if text.get(name)})
        if share < 1.0:
            texts = random.Random(seed).sample(texts, max(round(share * len(texts)), 1))
        found.append(Rarity(texts))
    return found


def field_signals(
    header: dict[str, Any], rarity: list[Rarity], at: int, left: str, right: str, cosine: Any
) -> Signals:
    """The signals of the values two records give to the text field `at`."""
    name = list(header["fields"])[at]
    a, b = header["texts"][left][name], header["texts"][right][name]
    return independent(a, b) | rarity[at].signals(a, b) | {"cosine": cosine or 0.0}


def rescore(path: Path, rules: dict[str, Rule], rarity: list[Rarity] | None = None) -> Scored:
    """Every pair of a file with the score each rule gives it: Univo's mean
    over fields, with the similarity of each text field replaced. A field
    without similarity today keeps none."""
    header, pairs = read(path)
    rarity = rarities(header) if rarity is None else rarity
    result = Scored(header, scores={name: array.array("d") for name in rules})
    modes = list(header["fields"].values())
    names = list(header["fields"])
    texts = header["texts"]
    # Two values are compared once: what each rule gives them, after what
    # the port of today's rule gives.
    cache: dict[tuple[int, str, str], list[float]] = {}
    for at, (left, right, score, coverage, fields) in enumerate(pairs):
        result.keys.append(pair(left, right))
        result.coverage.append(coverage)
        if score is None:
            for scores in result.scores.values():
                scores.append(math.nan)
            continue
        evidence = coverage * (header["weight"] or header["weights"][at])
        change = [0.0] * len(rules)
        for index, found in enumerate(fields):
            if found is None or found[0] is None:
                continue
            key = (index, texts[left][names[index]], texts[right][names[index]])
            given = cache.get(key)
            if given is None:
                if len(cache) >= 1 << 20:
                    cache.clear()
                values = field_signals(header, rarity, index, left, right, found[3])
                given = [today(values, modes[index])]
                given += [rule(values, modes[index]) for rule in rules.values()]
                cache[key] = given
            result.compared += 1
            result.disagreements += abs(given[0] - found[0]) > 1e-5
            for position in range(len(rules)):
                moved = given[position + 1] - found[0]
                # The engine rounds to 32 bits: a rule that gives what the
                # engine gave leaves its score as it is, to the last bit.
                change[position] += moved if abs(moved) > 1e-6 else 0.0
        for scores, moved in zip(result.scores.values(), change, strict=True):
            scores.append(score + moved / evidence)
    return result


def training(path: Path, family: Sequence[str]) -> tuple[list[list[float]], list[bool]]:
    """The signals and labels of the pairs of a one-field file that Univo
    scores today: what a score is learned from."""
    header, pairs = read(path)
    (mode,) = header["fields"].values()
    rarity = rarities(header)
    truth = {pair(*found) for found in header.get("truth", [])}
    rows, labels = [], []
    for at, (left, right, _, _, fields) in enumerate(pairs):
        if fields[0][0] is None:
            continue
        values = field_signals(header, rarity, 0, left, right, fields[0][3])
        rows.append([feature(values, mode, key) for key in features_of(family, mode)])
        labels.append(header["labels"][at] if "labels" in header else pair(left, right) in truth)
    return rows, labels


def learn(paths: Sequence[Path], family: Sequence[str]) -> tuple[Learned, int]:
    """A score learned from the labelled pairs of one-field files of one
    mode, and the number of pairs it was learned from."""
    rows: list[list[float]] = []
    labels: list[bool] = []
    mode = ""
    for path in paths:
        (mode,) = read(path)[0]["fields"].values()
        found, known = training(path, family)
        rows += found
        labels += known
    return Learned(features_of(family, mode), fit(rows, labels)), len(rows)


def by_mode(lexical: Learned, semantic: Learned) -> Rule:
    """One learned score per mode: a lexical field has no cosine."""

    def rule(signals: Signals, mode: str) -> float:
        return semantic(signals, mode) if mode == "semantic" else lexical(signals, mode)

    return rule


def best_f1(scores: Sequence[tuple[float, bool]], positives: int) -> dict[str, float] | None:
    """The threshold with the best F1 over scored, labelled pairs."""
    ranked = sorted(scores, key=lambda item: -item[0])
    best: dict[str, float] | None = None
    correct = 0
    for position, (score, label) in enumerate(ranked, start=1):
        correct += label
        if position < len(ranked) and ranked[position][0] == score:
            continue
        precision, recall = correct / position, correct / positives
        f1 = 2 * precision * recall / (precision + recall) if correct else 0.0
        if best is None or f1 > best["f1"]:
            best = {"threshold": score, "precision": precision, "recall": recall, "f1": f1}
    return best


def at_threshold(
    scores: Sequence[tuple[float, bool]], positives: int, threshold: float
) -> dict[str, float]:
    kept = [label for score, label in scores if score >= threshold]
    correct = sum(kept)
    precision = correct / len(kept) if kept else 1.0
    recall = correct / positives
    f1 = 2 * precision * recall / (precision + recall) if correct else 0.0
    return {"threshold": threshold, "precision": precision, "recall": recall, "f1": f1}


def labelled_pairs(splits: dict[str, Scored], name: str) -> dict[str, Any]:
    """Pairs scored alone: the ranking quality, the quality gate of
    `tools/quality` (recall at 98% precision on validation) and the best F1."""
    result: dict[str, Any] = {}
    # The guards of the critical corpus leave out pairs without any evidence;
    # the quality tools rank a pair without a returned score below the others.
    scored = {
        split: [
            ScoredPair(label, score)
            for label, score in zip(found.header["labels"], found.of(name), strict=True)
            if score is not None or found.header["corpus"] != "critical"
        ]
        for split, found in splits.items()
    }
    for split, pairs in scored.items():
        result[split] = {"auc": auc(pairs), "pairs": len(pairs)}
    if "validation" not in scored:
        return result
    gate = choose_threshold(scored["validation"])
    best = best_f1(
        [(p.score, p.label) for p in scored["validation"] if p.score is not None],
        sum(p.label for p in scored["validation"]),
    )
    for split, pairs in scored.items():
        if split == "train":
            continue
        result[split]["gate"] = {"threshold": gate, **metrics(pairs, gate)}
        if best is not None:
            known = [(p.score, p.label) for p in pairs if p.score is not None]
            result[split]["f1"] = at_threshold(
                known, sum(p.label for p in pairs), best["threshold"]
            )
    return result


def removals(splits: dict[str, Scored], name: str) -> dict[str, Any]:
    """`benchmarks/comparison/dedupe.py`: records removed by SemHash's rule,
    at the threshold of best F1 on validation."""
    curves: dict[str, dict[float, dict[str, float]]] = {}
    for split, found in splits.items():
        rows = sorted(found.header["texts"], key=int)
        texts = [found.header["texts"][row]["text"] for row in rows]
        entity = [found.header["entity"][row] for row in rows]
        pairs = [
            (int(left), int(right), score)
            for (left, right), score in zip(found.keys, found.of(name), strict=True)
            if score is not None
        ]
        possible = len(entity) - len(set(entity))
        curves[split] = {}
        for threshold in REMOVAL_THRESHOLDS:
            if name in LOWERING and threshold < found.header["floor"]:
                continue
            removed = greedy(texts, pairs, threshold)
            correct = sum(entity[row] == entity[kept] for row, kept in removed)
            precision = correct / len(removed) if removed else 1.0
            recall = correct / possible
            curves[split][threshold] = {
                "threshold": threshold,
                "removed": len(removed),
                "precision": precision,
                "recall": recall,
                "f1": 2 * precision * recall / (precision + recall) if correct else 0.0,
            }
    chosen = max(curves["validation"].values(), key=lambda p: (p["f1"], p["threshold"]))
    return {split: curve[chosen["threshold"]] for split, curve in curves.items()}


def within(entity: dict[str, str]) -> set[Pair]:
    members: dict[str, list[str]] = defaultdict(list)
    for record, name in entity.items():
        members[name].append(record)
    return {
        pair(a, b) for ids in members.values() for at, a in enumerate(ids) for b in ids[at + 1 :]
    }


def true_pairs(header: dict[str, Any]) -> set[Pair]:
    if "truth" in header:
        return {pair(*known) for known in header["truth"]}
    return within(header["entity"])


def schema_records(splits: dict[str, Scored], name: str) -> dict[str, dict[str, Any]]:
    """One schema of a record dataset, ranked by score and by score times
    coverage: for each, the thresholds `record_quality.py` chooses on
    validation, measured on test."""
    entities = splits["validation"].header["protocol"] == "deduplication"
    truth = {split: true_pairs(scored.header) for split, scored in splits.items()}
    by_ranking: dict[str, dict[str, Any]] = {}
    for ranking in ("", ", by coverage"):
        found: dict[str, dict[Pair, float]] = {}
        for split, scored in splits.items():
            floor = scored.header["floor"] - 1e-6 if name in LOWERING else -math.inf
            found[split] = {
                key: round(score * (coverage if ranking else 1.0), 6)
                for key, score, coverage in zip(
                    scored.keys, scored.scores[name], scored.coverage, strict=True
                )
                if score >= floor
            }
        measured: dict[str, Any] = {}
        for rule, best in thresholds(found["validation"], truth["validation"]).items():
            measured[rule] = best and {"validation": best}
            if best and "test" in found:
                measured[rule]["test"] = measure(found["test"], truth["test"], best["threshold"])
        if entities:
            entity = splits["validation"].header["entity"]
            groups = best_groups(found["validation"], entity, len(truth["validation"]))
            measured["entities"] = groups and {"validation": groups}
            if groups and "test" in found:
                entity = splits["test"].header["entity"]
                measured["entities"]["test"] = grouped(
                    found["test"], entity, len(truth["test"]), groups["threshold"]
                )
        by_ranking[splits["validation"].header["variant"] + ranking] = measured
    return by_ranking


def chosen_records(by_variant: dict[str, dict[str, Any]]) -> dict[str, Any]:
    """The schema and ranking with the best validation figure, per rule of
    `record_quality.py`."""
    result: dict[str, Any] = {}
    for rule, key in (("f1", "f1"), ("precise", "recall"), ("entities", "f1")):
        ranked = [
            (measured[rule]["validation"][key], variant)
            for variant, measured in by_variant.items()
            if measured.get(rule)
        ]
        if ranked:
            _, variant = max(ranked)
            result[rule] = {"variant": variant, **by_variant[variant][rule]}
    return result


# The schema being measured, read by the worker processes forked for it.
SHARED: dict[str, Scored] = {}


def shared_records(name: str) -> dict[str, dict[str, Any]]:
    return schema_records(SHARED, name)


def files(candidates: Path) -> dict[str, dict[str, dict[str, Path]]]:
    """The files of `candidates.py`: corpus, then schema, then split."""
    found: dict[str, dict[str, dict[str, Path]]] = {}
    for path in sorted(candidates.glob("*.jsonl")):
        with path.open(encoding="utf-8") as lines:
            header = json.loads(next(lines))
        splits = found.setdefault(header["corpus"], {}).setdefault(header["variant"], {})
        splits[header["split"]] = path
    return found


def evaluate(
    variants: dict[str, dict[str, Path]], rules: dict[str, Rule], splits: Sequence[str]
) -> dict[str, Any]:
    """Every rule on one corpus, with the protocol of that corpus."""
    result: dict[str, Any] = {
        "field_similarities_compared": 0,
        "port_disagreements": 0,
        "candidates": {},
        "rules": {name: {} for name in rules},
    }
    by_variant: dict[str, dict[str, dict[str, Any]]] = {name: {} for name in rules}
    for variant, paths in variants.items():
        scored = {split: rescore(paths[split], rules) for split in paths if split in splits}
        header = next(iter(scored.values())).header
        result["protocol"] = protocol = header["protocol"]
        for split, found in scored.items():
            result["field_similarities_compared"] += found.compared
            result["port_disagreements"] += found.disagreements
            labels = found.header.get("labels")
            truth = set() if labels else true_pairs(found.header)
            result["candidates"].setdefault(variant, {})[split] = {
                "pairs": len(found.keys),
                "true_pairs": sum(labels) if labels else len(truth),
                "true_pairs_among_them": sum(labels)
                if labels
                else sum(key in truth for key in found.keys),
            }
        if protocol == "pairs":
            for name in rules:
                result["rules"][name][variant] = labelled_pairs(scored, name)
        elif protocol == "removals":
            for name in rules:
                result["rules"][name][variant] = removals(scored, name)
        else:
            SHARED.clear()
            SHARED.update(scored)
            with multiprocessing.get_context("fork").Pool(PROCESSES) as pool:
                measured = pool.map(shared_records, list(rules), chunksize=1)
            for name, by_ranking in zip(rules, measured, strict=True):
                by_variant[name] |= by_ranking
    if protocol in ("linking", "deduplication"):
        for name in rules:
            result["rules"][name] = chosen_records(by_variant[name])
            result["rules"][name]["by_variant"] = {
                variant: {
                    rule: {
                        split: {
                            key: point[key] for key in ("threshold", "precision", "recall", "f1")
                        }
                        for split, point in measured[rule].items()
                    }
                    for rule in ("f1", "entities")
                    if measured.get(rule)
                }
                for variant, measured in by_variant[name].items()
            }
    return result


def drift(
    path: Path, rules: dict[str, Rule], cuts: dict[str, float], shares: Sequence[float], seeds: int
) -> dict[str, Any]:
    """Decisions that change when word rarity is counted over a share of the
    corpus instead of all of it, each rule at its own fixed threshold."""
    header = read(path)[0]
    whole = rescore(path, rules)
    result: dict[str, Any] = {}
    for name in rules:
        result[name] = {
            "threshold": cuts[name],
            "pairs": sum(not math.isnan(score) for score in whole.scores[name]),
            "kept": sum(score >= cuts[name] for score in whole.scores[name]),
            "shares": {},
        }
    for share in shares:
        partial = [rescore(path, rules, rarities(header, share, seed)) for seed in range(seeds)]
        for name in rules:
            flips, moves = [], []
            for found in partial:
                both = [
                    (a, b)
                    for a, b in zip(whole.scores[name], found.scores[name], strict=True)
                    if not math.isnan(a)
                ]
                flips.append(sum((a >= cuts[name]) != (b >= cuts[name]) for a, b in both))
                moves.append(sum(abs(a - b) for a, b in both) / len(both))
            result[name]["shares"][str(share)] = {
                "decisions_changed_mean": sum(flips) / len(flips),
                "decisions_changed_max": max(flips),
                "mean_absolute_change": sum(moves) / len(moves),
            }
    return result


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--candidates", type=Path, required=True, help="output of candidates.py")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--only", nargs="*", help="corpora to measure, all by default")
    parser.add_argument(
        "--validation", action="store_true", help="leave the test splits unread, while exploring"
    )
    arguments = parser.parse_args()
    found = files(arguments.candidates)
    splits = (
        ("train", "validation", "all") if arguments.validation else ("validation", "test", "all")
    )

    # Scores are learned from the train split of the ROR pairs, from the
    # validation half of Abt-Buy, and from both: never from a test split.
    sources = {
        "ROR": {mode: [found["ror_pairs"][mode]["train"]] for mode in ("lexical", "semantic")},
        "Abt-Buy": {
            "lexical": [found["abt_buy"]["name"]["validation"]],
            "semantic": [found["abt_buy"]["name by meaning"]["validation"]],
        },
    }
    sources["both"] = {
        mode: sources["ROR"][mode] + sources["Abt-Buy"][mode] for mode in sources["ROR"]
    }
    rules = dict(FIXED)
    learned: dict[str, Any] = {}
    for family, signals in FAMILIES.items():
        for source, paths in sources.items():
            name = f"learned, {family}, from {source}"
            models = {mode: learn(paths[mode], signals) for mode in paths}
            rules[name] = by_mode(models["lexical"][0], models["semantic"][0])
            learned[name] = {
                mode: {
                    "pairs": pairs,
                    "coefficients": dict(
                        zip(("intercept", *model.features), model.coefficients, strict=True)
                    ),
                }
                for mode, (model, pairs) in models.items()
            }
            print(f"{name}: learned", flush=True)

    corpora: dict[str, Any] = {}
    for corpus, variants in found.items():
        if arguments.only and corpus not in arguments.only:
            continue
        corpora[corpus] = evaluate(variants, rules, splits)
        print(
            f"{corpus}: {corpora[corpus]['port_disagreements']} disagreements with the engine "
            f"in {corpora[corpus]['field_similarities_compared']} field similarities",
            flush=True,
        )

    # Rules that read word rarity, each at the threshold validation gave it.
    rare = {name: rule for name, rule in rules.items() if "rarity" in name}
    drifts: dict[str, Any] = {}
    for corpus, variant in (("ror_pairs", "semantic"), ("abt_buy", "name by meaning")):
        if corpus not in corpora:
            continue
        measured = corpora[corpus]["rules"]
        if corpus == "ror_pairs":
            cuts = {name: measured[name][variant]["validation"]["f1"]["threshold"] for name in rare}
        else:
            cuts = {
                name: measured[name]["by_variant"][variant]["f1"]["validation"]["threshold"]
                for name in rare
            }
        path = found[corpus][variant]["validation"]
        drifts[f"{corpus}, {variant}, validation"] = drift(
            path, rare, cuts, DRIFT_SHARES, DRIFT_SEEDS
        )
        print(f"{corpus}: drift measured", flush=True)

    # Every schema is published for the fixed rules only: they are what the
    # guards of a rule that ships would be read from.
    for measured in corpora.values():
        for name in learned:
            measured["rules"][name].pop("by_variant", None)
    result = {
        "splits": list(splits),
        "ridge": RIDGE,
        "learned": learned,
        "corpora": corpora,
        "drift": drifts,
    }
    arguments.output.write_text(json.dumps(result, indent=2) + "\n")


if __name__ == "__main__":
    main()
