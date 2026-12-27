"""How often the record merged from copies has the values of the original.

Febrl 3 is a synthetic reference: each altered copy comes from an original that
the file also holds. The original is left out, and each rule of each tool
chooses the values of a record from the true group of its copies, two at least.
A value is right when it is that of the original. The groups are given, so only
the choice of the values is measured.

    python -I benchmarks/records/record_merge.py univo --cache /tmp/records-data \
        --output /tmp/merge-univo.json
"""

from __future__ import annotations

import argparse
import importlib.metadata
import json
import sys
import time
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
from record_datasets import Record, load

RULES = {
    "univo": ("most_common", "first", "longest"),
    # Its strategies that read the values alone; the first is its default.
    "goldenmatch": ("most_complete", "majority_vote", "longest_value", "first_non_null"),
}


def univo(copies: list[Record], columns: list[str], rule: Any) -> dict[str, dict[str, Any]]:
    from univo import Finder, Schema, Text

    rows = [{name: record[name] for name in ("id", *columns)} for record in copies]
    groups: dict[str, list[str]] = {}
    for record in copies:
        groups.setdefault(str(record["entity"]), []).append(str(record["id"]))
    finder = Finder(schema=Schema(id_field="id", fields={columns[0]: Text(mode="lexical")}))
    merged = finder.merge(rows, groups.values(), default=rule)
    return {entity: result.record for entity, result in zip(groups, merged, strict=True)}


def goldenmatch(copies: list[Record], columns: list[str], rule: str) -> dict[str, dict[str, Any]]:
    import pyarrow as pa
    from goldenmatch.config.schemas import GoldenRulesConfig
    from goldenmatch.core.golden import build_golden_records_batch

    entities = list(dict.fromkeys(str(record["entity"]) for record in copies))
    number = {entity: place for place, entity in enumerate(entities)}
    values: dict[str, list[Any]] = {name: [record[name] for record in copies] for name in columns}
    values["__cluster_id__"] = [number[str(record["entity"])] for record in copies]
    values["__row_id__"] = list(range(len(copies)))
    frame = pa.table(values)
    found = build_golden_records_batch(frame, GoldenRulesConfig(default_strategy=rule))
    return {
        entities[result["__cluster_id__"]]: {name: result[name]["value"] for name in columns}
        for result in found
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("tool", choices=sorted(RULES))
    parser.add_argument("--cache", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    arguments = parser.parse_args()
    dataset = load("febrl3", arguments.cache)
    merge = univo if arguments.tool == "univo" else goldenmatch
    columns = [name for name in dataset.records[0] if name not in ("id", "source", "entity")]
    lines = []
    for half in ("validation", "test"):
        records = dataset.half(half)
        originals = {r["entity"]: r for r in records if str(r["id"]).endswith("-org")}
        copies = [
            r for r in records if r["entity"] in originals and r is not originals[r["entity"]]
        ]
        sizes: dict[object, int] = {}
        for record in copies:
            sizes[record["entity"]] = sizes.get(record["entity"], 0) + 1
        copies = [record for record in copies if sizes[record["entity"]] > 1]
        for rule in RULES[arguments.tool]:
            started = time.perf_counter()
            merged = merge(copies, columns, rule)
            seconds = time.perf_counter() - started
            right = values = 0
            for entity, record in merged.items():
                for name in columns:
                    if originals[entity][name] is not None:
                        values += 1
                        right += record[name] == originals[entity][name]
            line = {
                "half": half,
                "rule": rule,
                "groups": len(merged),
                "values": values,
                "right": round(right / values, 4),
                "seconds": round(seconds, 4),
            }
            print(json.dumps(line), file=sys.stderr, flush=True)
            lines.append(line)
    result = {
        "tool": arguments.tool,
        "version": importlib.metadata.version(arguments.tool),
        "dataset": "febrl3",
        "rules": lines,
    }
    arguments.output.parent.mkdir(parents=True, exist_ok=True)
    arguments.output.write_text(json.dumps(result, indent=2) + "\n")


if __name__ == "__main__":
    main()
