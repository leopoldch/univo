"""Univo by probability on record datasets split into partitions.

The record datasets have no partition. Here each record gets one, as a
tenant or a country field would give, in several ways:

- by one of its own fields, whose values are skewed across the partitions it
  makes: the first names of the women of `historical_50k` are common among
  them and rare overall. A missing value is a partition of its own;
- by a hash of its entity, into 16 or 1,024 tenants that have nothing to do
  with the values: what a change of the frequencies must not harm.

The partition field is not compared. `find(min_probability=...)` runs on
each half with `partition_by`, and a true pair counts when its two records
are in one partition: the others are never compared.

For each split, the threshold in bits with the best F1 on the validation
half is measured once on the test half, as `record_quality.py` does. The
probabilities given are also read as they are, without a threshold chosen
on labels: precision and recall at 0.5 and 0.9, and the share of true pairs
by probability given.

    python -I benchmarks/records/record_partitions.py --dataset historical_50k \
        --cache /tmp/records-data --label main --output before.json

Run it once per build, then print both side by side:

    python -I benchmarks/records/record_partitions.py --compare before.json after.json
"""

from __future__ import annotations

import argparse
import hashlib
import json
import sys
from collections.abc import Callable
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
from record_datasets import HALVES, Pair, Record, load, pair
from record_quality import measure, thresholds

Split = Callable[[Record], str]

MIN_PROBABILITY = 0.05
GIVEN = (0.5, 0.9)
BINS = (0.05, 0.5, 0.9, 0.99, 0.999)


def by_field(name: str) -> Split:
    return lambda record: record[name] or "unknown"


def by_tenant(tenants: int) -> Split:
    def tenant(record: Record) -> str:
        digest = hashlib.sha256(f"tenant {record['entity']}".encode()).digest()
        return str(int.from_bytes(digest[:8], "big") % tenants)

    return tenant


# The schema chosen on the validation half without partitions
# (`results.json`), less the partition field.
FIELDS: dict[str, tuple[tuple[str, ...], tuple[str, ...]]] = {
    "historical_50k": (
        ("first_name", "surname", "dob", "postcode_fake", "birth_place"),
        ("occupation",),
    ),
    "febrl3": (
        (
            "given_name",
            "surname",
            "date_of_birth",
            "soc_sec_id",
            "street_number",
            "address_1",
            "address_2",
            "suburb",
            "postcode",
        ),
        ("state",),
    ),
}
SPLITS: dict[str, dict[str, Split]] = {
    "historical_50k": {
        "one partition": lambda record: "all",
        "gender": by_field("gender"),
        "occupation": by_field("occupation"),
        "birth_place": by_field("birth_place"),
        "birth_place, postcode area": by_field("birth_place"),
        "16 tenants": by_tenant(16),
        "1,024 tenants": by_tenant(1024),
    },
    "febrl3": {
        "one partition": lambda record: "all",
        "state": by_field("state"),
        "16 tenants": by_tenant(16),
    },
}


def postcode_area(record: Record) -> str | None:
    postcode = record["postcode_fake"]
    return postcode.split()[0] if postcode else None


# Fields a split reads another way: the area of a postcode, "se1" of
# "se1 7sg", is common in the place it belongs to and rare elsewhere.
DERIVED: dict[str, dict[str, Callable[[Record], str | None]]] = {
    "birth_place, postcode area": {"postcode_fake": postcode_area},
}


def weighed(
    fields: tuple[tuple[str, ...], tuple[str, ...]],
    records: list[Record],
    partition: dict[str, str],
    derived: dict[str, Callable[[Record], str | None]],
    threads: int | None,
) -> dict[Pair, tuple[float, float]]:
    """Pairs with their bits and probability."""
    from univo import Exact, Finder, Schema, Text

    text, exact = fields
    compared: dict[str, Text | Exact] = {name: Text() for name in text}
    compared |= {name: Exact() for name in exact}
    finder = Finder(
        schema=Schema(id_field="id", partition_by=("partition",), fields=compared),
        max_records=len(records),
        threads=threads,
    )
    rows = [
        {"id": record["id"], "partition": partition[str(record["id"])]}
        | {name: derived[name](record) if name in derived else record[name] for name in compared}
        for record in records
    ]
    report = finder.find(rows, min_probability=MIN_PROBABILITY, limit=2**31 - 1)
    return {
        pair(str(match.left_id), str(match.right_id)): (
            match.weight or 0.0,
            match.probability or 0.0,
        )
        for match in report.matches
    }


def at_probability(
    found: dict[Pair, tuple[float, float]], truth: set[Pair], minimum: float
) -> dict[str, float]:
    kept = [key for key, (_, probability) in found.items() if probability >= minimum]
    correct = sum(key in truth for key in kept)
    precision = correct / len(kept) if kept else 1.0
    recall = correct / len(truth) if truth else 1.0
    return {
        "pairs": len(kept),
        "precision": precision,
        "recall": recall,
        "f1": 2 * precision * recall / (precision + recall) if correct else 0.0,
    }


def calibration(
    found: dict[Pair, tuple[float, float]], truth: set[Pair]
) -> list[dict[str, float | int]]:
    """Pairs, mean probability given and share of true pairs, by probability given."""
    rows: list[dict[str, float | int]] = []
    for position, low in enumerate(BINS):
        high = BINS[position + 1] if position + 1 < len(BINS) else 2.0
        inside = [(key, p) for key, (_, p) in found.items() if low <= p < high]
        rows.append(
            {
                "from": low,
                "pairs": len(inside),
                "given": sum(p for _, p in inside) / len(inside) if inside else 0.0,
                "true": sum(key in truth for key, _ in inside) / len(inside) if inside else 0.0,
            }
        )
    return rows


def run(dataset_name: str, cache: Path, halves: list[str], threads: int | None) -> list[Any]:
    dataset = load(dataset_name, cache)
    runs = []
    for split_name, split in SPLITS[dataset_name].items():
        text, exact = FIELDS[dataset_name]
        skip = split_name.split(",")[0]
        fields = (
            tuple(name for name in text if name != skip),
            tuple(name for name in exact if name != skip),
        )
        measured: dict[str, Any] = {"dataset": dataset_name, "split": split_name, "halves": {}}
        found: dict[str, dict[Pair, tuple[float, float]]] = {}
        truth: dict[str, set[Pair]] = {}
        partition: dict[str, dict[str, str]] = {}
        for half in halves:
            records = dataset.half(half)
            partition[half] = {str(record["id"]): split(record) for record in records}
            truth[half] = {
                key
                for key in dataset.truth_of(half)
                if partition[half][key[0]] == partition[half][key[1]]
            }
            found[half] = weighed(
                fields, records, partition[half], DERIVED.get(split_name, {}), threads
            )
            measured["halves"][half] = {
                "records": len(records),
                "partitions": len(set(partition[half].values())),
                "true_pairs": len(truth[half]),
                "true_pairs_without_partitions": len(dataset.truth_of(half)),
                "pairs_written": len(found[half]),
                "given": {
                    str(minimum): at_probability(found[half], truth[half], minimum)
                    for minimum in GIVEN
                },
                "calibration": calibration(found[half], truth[half]),
            }
        bits = {half: {key: weight for key, (weight, _) in found[half].items()} for half in halves}
        if "validation" in halves:
            best = thresholds(bits["validation"], truth["validation"])["f1"]
            measured["best_f1"] = best and {"validation": best}
            if best and "test" in halves:
                measured["best_f1"]["test"] = measure(
                    bits["test"], truth["test"], best["threshold"]
                )
        runs.append(measured)
        print(json.dumps({"split": split_name, **summary(measured)}), flush=True)
    return runs


def summary(measured: dict[str, Any]) -> dict[str, Any]:
    line: dict[str, Any] = {}
    for half, values in measured["halves"].items():
        line[half] = {
            "partitions": values["partitions"],
            "true_pairs": values["true_pairs"],
            **{
                f"at {minimum}": [round(point[key], 4) for key in ("precision", "recall", "f1")]
                for minimum, point in values["given"].items()
            },
        }
    for half, point in (measured.get("best_f1") or {}).items():
        line[f"best f1, {half}"] = [
            round(point[key], 4) for key in ("threshold", "precision", "recall", "f1")
        ]
    return line


def compare(before: Path, after: Path) -> None:
    """Both builds side by side, as the tables of the README."""
    sides = [json.loads(path.read_text()) for path in (before, after)]
    labels = [side["label"] for side in sides]
    runs = [{(run["dataset"], run["split"]): run for run in side["runs"]} for side in sides]
    print("| Dataset, split | Partitions | True pairs | Build | Best F1: precision / recall | F1 |")
    print("| --- | --- | --- | --- | --- | --- |")
    for key in runs[0]:
        for label, side in zip(labels, runs, strict=True):
            test, best = side[key]["halves"]["test"], side[key]["best_f1"]["test"]
            print(
                f"| `{key[0]}`, {key[1]} | {test['partitions']:,} | {test['true_pairs']:,} "
                f"| {label} | {best['precision']:.1%} / {best['recall']:.1%} | {best['f1']:.3f} |"
            )
    for minimum in GIVEN:
        print(f"\nAt a probability of {minimum}, test half:\n")
        print("| Dataset, split | Build | Pairs | Precision / recall | F1 |")
        print("| --- | --- | --- | --- | --- |")
        for key in runs[0]:
            for label, side in zip(labels, runs, strict=True):
                point = side[key]["halves"]["test"]["given"][str(minimum)]
                print(
                    f"| `{key[0]}`, {key[1]} | {label} | {point['pairs']:,} "
                    f"| {point['precision']:.1%} / {point['recall']:.1%} | {point['f1']:.3f} |"
                )
    print("\nProbabilities against labels, test half:\n")
    print("| Dataset, split | Build | " + " | ".join(f"from {low}" for low in BINS) + " |")
    print("| --- | --- | " + " | ".join("---" for _ in BINS) + " |")
    for key in runs[0]:
        for label, side in zip(labels, runs, strict=True):
            cells = [
                f"{row['given']:.3f} given, {row['true']:.3f} true ({row['pairs']:,})"
                for row in side[key]["halves"]["test"]["calibration"]
            ]
            print(f"| `{key[0]}`, {key[1]} | {label} | " + " | ".join(cells) + " |")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--compare", type=Path, nargs=2, metavar=("BEFORE", "AFTER"))
    parser.add_argument("--dataset", choices=sorted(SPLITS), action="append")
    parser.add_argument("--cache", type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--label", default="", help="the build measured, for the tables")
    parser.add_argument("--halves", nargs="+", choices=HALVES, default=list(HALVES))
    parser.add_argument("--threads", type=int)
    arguments = parser.parse_args()
    if arguments.compare:
        compare(*arguments.compare)
        return
    if not (arguments.dataset and arguments.cache and arguments.output):
        parser.error("--dataset, --cache and --output are required to measure")
    import univo

    runs = []
    for name in arguments.dataset:
        runs += run(name, arguments.cache, arguments.halves, arguments.threads)
    result = {
        "tool": "univo by probability",
        "version": univo.__version__,
        "label": arguments.label,
        "min_probability": MIN_PROBABILITY,
        "runs": runs,
    }
    arguments.output.parent.mkdir(parents=True, exist_ok=True)
    arguments.output.write_text(json.dumps(result, indent=2) + "\n")


if __name__ == "__main__":
    main()
