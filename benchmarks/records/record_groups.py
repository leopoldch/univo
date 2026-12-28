"""Entities each tool proposes on the deduplication datasets, by its own grouping.

`record_quality.py` closes the pairs of every tool the same way. Here each tool
groups the records itself, and is measured on every pair inside its groups:

- `univo`: `Finder.group(min_probability=...)`, with weights learned from the
  records;
- `goldenmatch`: `dedupe_df`, with its zero configuration and with its
  probabilistic one, at several link thresholds.

Each setting is run on the validation half; the one with the best F1 is then
run once on the test half. Splink closes its pairs transitively, which is what
`record_quality.py` measures.

    python -I benchmarks/records/record_groups.py univo --dataset historical_50k \
        --cache /tmp/records-data --output /tmp/groups-univo.json
"""

from __future__ import annotations

import argparse
import importlib.metadata
import json
import os
import sys
import time
from collections import Counter
from collections.abc import Iterable
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
from record_datasets import Dataset, Record, load

Setting = dict[str, Any]
FEBRL = [
    "given_name",
    "surname",
    "date_of_birth",
    "soc_sec_id",
    "street_number",
    "address_1",
    "address_2",
    "suburb",
    "postcode",
    "state",
]
PERSON = ["first_name", "surname", "dob", "postcode_fake", "birth_place"]
COLUMNS = {
    "febrl3": {"every column": FEBRL},
    "historical_50k": {
        "names, birth, postcode, occupation": [*PERSON, "occupation"],
        "every column": ["full_name", *PERSON, "gender", "occupation"],
    },
}
PROBABILITIES = (0.3, 0.5, 0.7, 0.8, 0.9, 0.95, 0.99, 0.999)


def quality(groups: Iterable[Iterable[str]], records: list[Record]) -> dict[str, float]:
    """Precision, recall and F1 of the pairs of records inside `groups`."""
    entity = {str(record["id"]): str(record["entity"]) for record in records}
    true = sum(size * (size - 1) // 2 for size in Counter(entity.values()).values())
    found = correct = largest = 0
    for group in groups:
        members = [entity[member] for member in group]
        largest = max(largest, len(members))
        found += len(members) * (len(members) - 1) // 2
        correct += sum(size * (size - 1) // 2 for size in Counter(members).values())
    return {
        "precision": correct / found if found else 1.0,
        "recall": correct / true,
        "f1": 2 * correct / (found + true),
        "largest_group": largest,
    }


def univo(records: list[Record], columns: list[str], setting: Setting) -> list[tuple[str, ...]]:
    from univo import Exact, Finder, Schema, Text

    exact = ("occupation", "gender", "state")
    fields = {name: Exact() if name in exact else Text() for name in columns}
    finder = Finder(schema=Schema(id_field="id", fields=fields), max_records=len(records))
    rows = [{key: record[key] for key in ("id", *columns)} for record in records]
    groups = finder.group(rows, min_probability=setting["min_probability"])
    return [tuple(str(member) for member in group.members) for group in groups.groups]


def goldenmatch(records: list[Record], columns: list[str], setting: Setting) -> list[list[str]]:
    # Each run is independent: nothing kept in the home directory.
    os.environ["GOLDENMATCH_AUTOCONFIG_MEMORY"] = "0"
    import goldenmatch as gm
    import pyarrow as pa

    rows = pa.table({name: [record[name] for record in records] for name in columns})
    config = None
    if setting["mode"] == "probabilistic":
        from goldenmatch.core.autoconfig import auto_configure_probabilistic_df

        config = auto_configure_probabilistic_df(rows)
        if setting["link_threshold"] is not None:
            for key in config.get_matchkeys():
                key.link_threshold = setting["link_threshold"]
    clusters = gm.dedupe_df(rows, config=config).clusters.values()
    return [
        [str(records[row]["id"]) for row in cluster["members"]]
        for cluster in clusters
        if len(cluster["members"]) > 1
    ]


def settings(tool: str, dataset: Dataset) -> list[Setting]:
    names = list(COLUMNS[dataset.name])
    if tool == "univo":
        return [{"columns": n, "min_probability": p} for n in names for p in PROBABILITIES]
    thresholds = (None, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7)
    return [{"columns": n, "mode": "zero-config"} for n in names] + [
        {"columns": n, "mode": "probabilistic", "link_threshold": t}
        for n in names
        for t in thresholds
    ]


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("tool", choices=("univo", "goldenmatch"))
    parser.add_argument("--dataset", choices=sorted(COLUMNS), required=True)
    parser.add_argument("--cache", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    arguments = parser.parse_args()
    dataset = load(arguments.dataset, arguments.cache)
    group = univo if arguments.tool == "univo" else goldenmatch

    def run(half: str, setting: Setting) -> dict[str, Any]:
        records = dataset.half(half)
        columns = COLUMNS[dataset.name][setting["columns"]]
        started = time.perf_counter()
        groups = group(records, columns, setting)
        seconds = round(time.perf_counter() - started, 2)
        measured = quality(groups, records)
        rounded = {key: round(value, 4) for key, value in measured.items()}
        line = {"half": half, "setting": setting, "seconds": seconds, **rounded}
        print(json.dumps(line), file=sys.stderr, flush=True)
        return line

    validation = [run("validation", setting) for setting in settings(arguments.tool, dataset)]
    best = max(validation, key=lambda line: float(line["f1"]))
    result = {
        "tool": arguments.tool,
        "version": importlib.metadata.version(arguments.tool),
        "dataset": dataset.name,
        "validation": validation,
        "test": run("test", best["setting"]),
    }
    arguments.output.parent.mkdir(parents=True, exist_ok=True)
    arguments.output.write_text(json.dumps(result, indent=2) + "\n")


if __name__ == "__main__":
    main()
