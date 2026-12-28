"""Entities found after a number of yes or no answers, by Univo and by Dedupe.

Each tool asks its own questions, one at a time, and gets the true answer:
`Finder.suggest` for Univo, `Dedupe.uncertain_pairs` for Dedupe. After 10, 20,
40 and 80 answers, it groups the records itself, and is measured on every pair
inside its groups:

- `univo`: `Finder.group(min_probability=..., labels=...)`;
- `dedupe`: `Dedupe.partition(threshold=...)`, with the fields of its own
  examples for its two datasets, a random sample of the records per seed.

The minimum probability of the one and the threshold of the other are chosen
on the validation half, for each number of answers; the test half is run once
with them. Univo is deterministic: a seed only changes the order of the records.

    python -I benchmarks/records/record_labels.py univo --dataset chicago \
        --cache /tmp/records-data --output /tmp/labels-univo.json
"""

from __future__ import annotations

import argparse
import importlib.metadata
import io
import json
import random
import statistics
import sys
import time
import warnings
from collections.abc import Callable, Iterable, Mapping
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
from record_datasets import HALVES, Record, load
from record_groups import quality

ANSWERS = (0, 10, 20, 40, 80)
MINIMUMS = (0.1, 0.2, 0.3, 0.5, 0.7, 0.9)
# The kind of each column: a text or a value compared by equality.
COLUMNS = {
    "chicago": {"name": "text", "address": "text", "zip": "exact", "phone": "text"},
    "restaurants": {"name": "text", "address": "text", "city": "text", "cuisine": "text"},
    "historical_50k": {
        "first_name": "text",
        "surname": "text",
        "dob": "text",
        "postcode_fake": "text",
        "birth_place": "text",
        "occupation": "exact",
    },
}
# The groups at each minimum, after a number of answers.
Measure = Callable[[int, Mapping[float, Iterable[Iterable[str]]], float], None]


def univo(records: list[Record], columns: dict[str, str], seed: int, measure: Measure) -> None:
    from univo import Exact, Finder, Schema, Text

    fields = {name: Text() if kind == "text" else Exact() for name, kind in columns.items()}
    finder = Finder(schema=Schema(id_field="id", fields=fields), max_records=len(records))
    entity = {record["id"]: record["entity"] for record in records}
    rows = [{key: record[key] for key in ("id", *columns)} for record in records]
    random.Random(seed).shuffle(rows)
    labels: list[tuple[str | int, str | int, bool]] = []
    for answers in ANSWERS:
        while len(labels) < answers:
            (asked,) = finder.suggest(rows, limit=1, labels=labels).matches
            pair = (asked.left_id, asked.right_id)
            labels.append((*pair, entity[str(pair[0])] == entity[str(pair[1])]))
        started = time.perf_counter()
        finder.group(rows, min_probability=0.5, labels=labels)
        seconds = time.perf_counter() - started
        groups = {
            minimum: [
                [str(member) for member in group.members]
                for group in finder.group(rows, min_probability=minimum, labels=labels).groups
            ]
            for minimum in MINIMUMS
        }
        measure(answers, groups, seconds)


def dedupe_fields(dataset_columns: dict[str, str]) -> list[Any]:
    from dedupe import variables  # type: ignore[attr-defined]

    if "cuisine" in dataset_columns:  # benchmarks/canonical.py of Dedupe
        return [
            variables.String("name"),
            variables.Exact("name"),
            variables.String("address"),
            variables.ShortString("cuisine", has_missing=True),
            variables.ShortString("city"),
        ]
    # csv_example.py of its examples, for the Chicago columns.
    kinds = {"text": variables.String, "exact": variables.Exact}
    return [
        kinds[kind](name, has_missing=name not in ("name", "address"))
        for name, kind in dataset_columns.items()
    ]


def dedupe(records: list[Record], columns: dict[str, str], seed: int, measure: Measure) -> None:
    import dedupe
    import numpy

    warnings.simplefilter("ignore", FutureWarning)  # scikit-learn, at each answer
    random.seed(seed)
    numpy.random.seed(seed)
    # It asks for generators without a seed: each call gets another one, as
    # without this line, but the same from one run to the next.
    generator, seeds = numpy.random.default_rng, numpy.random.SeedSequence(seed)
    numpy.random.default_rng = lambda given=None: generator(
        seeds.spawn(1)[0] if given is None else given
    )
    entity = {record["id"]: record["entity"] for record in records}
    data = {
        record["id"]: {
            "id": record["id"],
            **{key: value.lower() if (value := record[key]) else None for key in columns},
        }
        for record in records
    }
    # Its examples have no missing name nor address.
    for row in data.values():
        for key in ("name", "address"):
            if key in columns:
                row[key] = row[key] or " "

    def prepared(answers: io.StringIO | None = None) -> Any:
        fields = dedupe_fields(columns)
        model = dedupe.Dedupe(fields, num_cores=1, in_memory=True)  # type: ignore[attr-defined]
        model.prepare_training(data, training_file=answers)
        return model

    asking = prepared()
    labels = {"match": 0, "distinct": 0}
    for answers in ANSWERS[1:]:
        while sum(labels.values()) < answers:
            (asked,) = asking.uncertain_pairs()
            same = entity[asked[0]["id"]] == entity[asked[1]["id"]]
            answer = "match" if same else "distinct"
            labels[answer] += 1
            empty: dict[str, list[Any]] = {"match": [], "distinct": []}
            asking.mark_pairs({**empty, answer: [asked]})
        if not all(labels.values()):
            continue  # It cannot learn from one kind of answer.
        # Training ends the questions of a model: another one is trained on
        # the answers, as its examples do from the file they save.
        saved = io.StringIO()
        asking.write_training(saved)
        saved.seek(0)
        started = time.perf_counter()
        model = prepared(saved)
        model.train()
        model.partition(data, 0.5)
        seconds = time.perf_counter() - started
        groups = {
            minimum: [[str(member) for member in members] for members, _ in found]
            for minimum in MINIMUMS
            for found in [model.partition(data, minimum)]
        }
        measure(answers, groups, seconds)


def lines_of(tool: str, dataset: str, cache: Path, half: str, seed: int) -> list[dict[str, Any]]:
    records = load(dataset, cache).half(half)
    lines: list[dict[str, Any]] = []

    def measure(
        answers: int, groups: Mapping[float, Iterable[Iterable[str]]], seconds: float
    ) -> None:
        for minimum, found in groups.items():
            measured = quality(found, records)
            line = {"half": half, "seed": seed, "answers": answers, "minimum": minimum}
            rounded = {key: round(value, 4) for key, value in measured.items()}
            lines.append({**line, "seconds": round(seconds, 2), **rounded})

    run = univo if tool == "univo" else dedupe
    run(records, COLUMNS[dataset], seed, measure)
    return lines


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("tool", choices=("univo", "dedupe"))
    parser.add_argument("--dataset", choices=sorted(COLUMNS), required=True)
    parser.add_argument("--cache", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--seeds", type=int, default=20)
    parser.add_argument("--jobs", type=int, default=1, help="1 to read the seconds")
    arguments = parser.parse_args()
    dataset = load(arguments.dataset, arguments.cache)

    tasks = [(half, seed) for half in HALVES for seed in range(arguments.seeds)]
    given = (arguments.tool, arguments.dataset, arguments.cache)
    with ProcessPoolExecutor(arguments.jobs, max_tasks_per_child=1) as pool:
        started = [pool.submit(lines_of, *given, *task) for task in tasks]
        lines = [line for one in started for line in one.result()]

    def of(half: str, answers: int, minimum: float, key: str) -> list[float]:
        return [
            line[key]
            for line in lines
            if (line["half"], line["answers"], line["minimum"]) == (half, answers, minimum)
        ]

    results = []
    for answers in ANSWERS:
        if not of("validation", answers, MINIMUMS[0], "f1"):
            continue
        minimum = max(
            MINIMUMS,
            key=lambda value, answers=answers: statistics.mean(  # type: ignore[misc]
                of("validation", answers, value, "f1")
            ),
        )
        test = {
            key: round(statistics.mean(of("test", answers, minimum, key)), 4)
            for key in ("precision", "recall", "f1")
        }
        scores = of("test", answers, minimum, "f1")
        results.append(
            {
                "answers": answers,
                "minimum": minimum,
                "runs": len(scores),
                **test,
                "f1_median": round(statistics.median(scores), 4),
                "f1_range": [min(scores), max(scores)],
                "f1_at_0.5": round(statistics.mean(of("test", answers, 0.5, "f1")), 4),
                "seconds": statistics.median(of("test", answers, minimum, "seconds")),
            }
        )
        print(dataset.name, arguments.tool, json.dumps(results[-1]), file=sys.stderr, flush=True)
    output = {
        "tool": arguments.tool,
        "version": importlib.metadata.version(arguments.tool),
        "dataset": dataset.name,
        "test": results,
        "runs": lines,
    }
    arguments.output.parent.mkdir(parents=True, exist_ok=True)
    arguments.output.write_text(json.dumps(output, indent=2) + "\n")


if __name__ == "__main__":
    main()
