"""Entities each tool proposes from a whole table, without any setting.

Both tools get every column of the table but the truth, the identifier
included, as a person who knows nothing of it would give them:

- `univo`: `suggest_schema`, then `Finder.group` at a minimum probability of
  0.9 whatever the data;
- `goldenmatch`: `dedupe_df` without a configuration;
- `goldenmatch-probabilistic`: `dedupe_df` with the configuration that
  `auto_configure_probabilistic_df` makes, its other automatic mode.

The rules of `suggest_schema` and the 0.9 were chosen on the validation
halves, febrl4 left aside, and on seed 31 of the synthetic persons
(`docs/design/suggested-schema.md`). The test halves are measured once.
febrl4, made to link two sources, is given here as one table.

    python -I benchmarks/records/record_automatic.py univo --dataset chicago --half test \
        --cache /tmp/records-data

prints one line of JSON. `--dataset persons` reads the synthetic persons of
`benchmarks/comparison/large_persons.py`, with `--count` and `--seed`.
"""

from __future__ import annotations

import argparse
import importlib.metadata
import json
import os
import resource
import sys
import time
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "comparison"))
sys.path.insert(0, str(Path(__file__).resolve().parent))
from record_datasets import HALVES, Record, load
from record_groups import quality

DATASETS = ("chicago", "restaurants", "febrl3", "febrl4", "historical_50k")
MIN_PROBABILITY = 0.9


def persons(count: int, seed: int) -> list[Record]:
    from large_persons import table

    rows = table(count, seed)
    # The column of the truth has two names in tables written over time.
    truth = "person" if "person" in rows.column_names else "entity"
    return [
        {
            **{key: value for key, value in row.items() if key != truth},
            "id": str(row["id"]),
            "entity": str(row[truth]),
        }
        for row in rows.to_pylist()
    ]


def univo(rows: Any) -> tuple[list[list[int]], dict[str, Any]]:
    from univo import Finder, suggest_schema

    suggestion = suggest_schema(rows)
    suggested = time.perf_counter()
    finder = Finder(schema=suggestion.schema, max_records=len(rows))
    groups = finder.group(rows, min_probability=MIN_PROBABILITY, max_pairs=10_000_000)
    position = {name: row for row, name in enumerate(rows["id"].to_pylist())}
    members = [[position[member] for member in group.members] for group in groups.groups]
    return members, {"suggested": suggested, "schema": str(suggestion).splitlines()}


def goldenmatch(rows: Any, probabilistic: bool) -> tuple[list[list[int]], dict[str, Any]]:
    import goldenmatch as gm
    from goldenmatch.core.autoconfig import auto_configure_probabilistic_df

    config = auto_configure_probabilistic_df(rows) if probabilistic else None
    clusters = gm.dedupe_df(rows, config=config).clusters.values()
    return [cluster["members"] for cluster in clusters if len(cluster["members"]) > 1], {}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("tool", choices=("univo", "goldenmatch", "goldenmatch-probabilistic"))
    parser.add_argument("--dataset", choices=(*DATASETS, "persons"), required=True)
    parser.add_argument("--half", choices=HALVES, default="test")
    parser.add_argument("--count", type=int, default=100_000)
    parser.add_argument("--seed", type=int, default=33)
    parser.add_argument("--cache", type=Path, help="the folder of record_datasets.py")
    arguments = parser.parse_args()
    # Each run is independent: nothing kept in the home directory.
    os.environ["GOLDENMATCH_AUTOCONFIG_MEMORY"] = "0"

    import pyarrow as pa

    if arguments.dataset == "persons":
        data = {"count": arguments.count, "seed": arguments.seed}
        records = persons(arguments.count, arguments.seed)
    elif arguments.cache is None:
        parser.error("--cache is needed for this dataset")
    else:
        data = {"half": arguments.half}
        records = load(arguments.dataset, arguments.cache).half(arguments.half)
    columns = [key for key in records[0] if key not in ("entity", "source")]
    rows = pa.table({name: [record[name] for record in records] for name in columns})
    name = arguments.tool.split("-")[0]
    __import__(name)

    started = time.perf_counter()
    if name == "univo":
        groups, extra = univo(rows)
    else:
        groups, extra = goldenmatch(rows, arguments.tool != name)
    seconds = time.perf_counter() - started
    if "suggested" in extra:
        extra["suggest_seconds"] = round(extra.pop("suggested") - started, 3)
    ids = [[str(records[row]["id"]) for row in group] for group in groups]
    line = {
        "tool": arguments.tool,
        "version": importlib.metadata.version(name),
        "dataset": arguments.dataset,
        **data,
        "seconds": round(seconds, 2),
        "peak_mib": resource.getrusage(resource.RUSAGE_SELF).ru_maxrss // 1024,
        **{key: round(value, 4) for key, value in quality(ids, records).items()},
        **extra,
    }
    print(json.dumps(line))


if __name__ == "__main__":
    main()
