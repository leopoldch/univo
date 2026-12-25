"""Univo's candidate pairs on every corpus of the word-rarity spike, with the
score and the field similarities it gives them today.

Nothing is rescored here: `word_rarity.py` reads these files. Each corpus
keeps the protocol it is published with:

- `abt_buy`, `dblp_acm`, `febrl3`, `febrl4`, `historical_50k`: the record
  benchmark (`benchmarks/records`), every schema of `record_pairs_univo.py`,
  `find` for deduplication and `search` keeping ten matches for linking,
  down to the same lowest score.
- `ror_pairs`: the labelled pairs of `ror-alias-v2`, each scored alone, as
  `tools/quality/evaluate_quality.py` does. The train split is written too:
  it is what scores are learned from.
- `ror_names`: the distinct names of a split, deduplicated by `find`, as
  `benchmarks/comparison/dedupe.py` does.
- `critical`: the pairs of the critical corpus without a constraint, with
  the schema of their profile, as the two guards of
  `crates/univo-core/tests/comparison_corpus.rs` and
  `crates/univo-engine/tests/semantic_corpus.rs`.

One file per corpus, schema and split: a header, then one pair per line,
`[left, right, score, coverage, fields]`, where `fields` gives for each text
field its similarity, its signal, whether it contradicts, and the cosine of
a semantic field before any rule.

    python -I benchmarks/spikes/word-rarity/candidates.py --records /tmp/records-data \
        --ror /tmp/ror-pairs.jsonl --model-path /path/to/default-model --output /tmp/word-rarity
"""

from __future__ import annotations

import argparse
import array
import json
import math
import sys
from collections.abc import Iterable, Iterator
from pathlib import Path
from typing import Any, Literal

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "records"))
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "comparison"))
sys.path.insert(0, str(Path(__file__).resolve().parent))
from dedupe import load_splits
from record_datasets import HALVES, Dataset, Record, load
from record_pairs_univo import LINK_LIMIT, SCHEMAS
from signals import normalize
from univo import Exact, Finder, Match, Schema, Text
from univo.models import _load

Mode = Literal["lexical", "semantic"]
Fields = dict[str, Text | Exact]
# A split: its header, then its pairs.
Split = tuple[dict[str, Any], list[list[Any]]]
FLOORS = {"historical_50k": 0.6}
THREADS = 4
EVERY_PAIR = 2**31 - 1
CRITICAL = Path(__file__).resolve().parents[3] / "tests" / "fixtures" / "critical" / "cases.jsonl"


class Cosines:
    """The cosine of two texts with the default model, as a semantic field
    computes it before any rule: a match gives it only when no rule applied."""

    def __init__(self, model_path: str) -> None:
        self.model = _load(model_path, hub_url=None, offline=True, cache_dir=None)
        self.vectors: dict[str, array.array[float] | None] = {}

    def embed(self, texts: Iterable[str]) -> None:
        new = sorted({text for text in texts if text not in self.vectors})
        raw, absent = self.model.encode([normalize(text) for text in new])
        values = array.array("f", raw)
        size = len(values) // len(new) if new else 0
        for at, text in enumerate(new):
            self.vectors[text] = values[at * size : (at + 1) * size]
        for at in absent:
            self.vectors[new[at]] = None

    def of(self, left: str, right: str) -> float | None:
        self.embed((left, right))
        a, b = self.vectors[left], self.vectors[right]
        if a is None or b is None:
            return None
        norm = math.sqrt(sum(x * x for x in a) * sum(y * y for y in b))
        cosine = sum(x * y for x, y in zip(a, b, strict=True)) / norm if norm else 0.0
        return min(max(cosine, 0.0), 1.0)


def finder(fields: Fields, records: int, model: str | None, partitions: bool = False) -> Finder:
    return Finder(
        schema=Schema(id_field="id", fields=fields, partition_by=["pair"] if partitions else []),
        model_path=model,
        offline=True,
        threads=THREADS,
        max_records=max(records, 1),
        max_semantic_comparisons=2**62,
    )


def text_fields(fields: Fields) -> dict[str, str]:
    """The text fields of a schema and how each is scored: hybrid is lexical."""
    return {
        name: "semantic" if field.mode == "semantic" else "lexical"
        for name, field in fields.items()
        if isinstance(field, Text)
    }


def pair_row(
    match: Match,
    left: str,
    right: str,
    modes: dict[str, str],
    texts: dict[str, dict[str, Any]],
    cosines: Cosines | None,
) -> list[Any]:
    signal = dict(reason.split(": ", 1) for reason in match.reasons if "normalized" not in reason)
    fields = []
    for name, mode in modes.items():
        cosine = None
        a, b = texts[left].get(name), texts[right].get(name)
        if mode == "semantic" and cosines is not None and a is not None and b is not None:
            cosine = cosines.of(a, b)
        fields.append(
            [match.field_scores.get(name), signal.get(name), name in match.conflicts, cosine]
        )
    return [left, right, match.score, match.coverage, fields]


def record_split(
    dataset: Dataset, fields: Fields, records: list[Record], model: str | None
) -> Split:
    """The pairs of one half of a record dataset, as `record_pairs_univo.scored`."""
    floor = FLOORS.get(dataset.name, 0.5)
    modes = text_fields(fields)
    cosines = Cosines(model) if model and "semantic" in modes.values() else None
    rows = [{key: record[key] for key in ("id", *fields)} for record in records]
    texts = {str(row["id"]): {name: row[name] for name in modes} for row in rows}
    index = finder(fields, len(rows), model)
    pairs = []
    if dataset.linking:
        stored = [row for row, record in zip(rows, records, strict=True) if record["source"] == "a"]
        index.add(stored)
        for row, record in zip(rows, records, strict=True):
            if record["source"] == "b":
                for match in index.search(row, min_score=floor, limit=LINK_LIMIT).matches:
                    left, right = str(match.right_id), str(row["id"])
                    pairs.append(pair_row(match, left, right, modes, texts, cosines))
    else:
        for match in index.find(rows, min_score=floor, limit=EVERY_PAIR).matches:
            left, right = str(match.left_id), str(match.right_id)
            pairs.append(pair_row(match, left, right, modes, texts, cosines))
    header: dict[str, Any] = {
        "texts": texts,
        "entity": {str(record["id"]): str(record["entity"]) for record in records},
    }
    if dataset.linking:
        header["truth"] = sorted(pair for pair in dataset.truth if pair[0] in texts)
    return header, pairs


def record_files(name: str, cache: Path, model: str | None) -> Iterator[Split]:
    dataset = load(name, cache)
    for variant, fields in SCHEMAS[name].items():
        for half in HALVES:
            header, pairs = record_split(dataset, fields, dataset.half(half), model)
            header |= {
                "corpus": name,
                "variant": variant,
                "split": half,
                "protocol": "linking" if dataset.linking else "deduplication",
                "fields": text_fields(fields),
                "weight": len(fields),
                "floor": FLOORS.get(name, 0.5),
            }
            yield header, pairs


def alone(
    rows: list[tuple[dict[str, Any], dict[str, Any]]],
    fields: Fields,
    model: str | None,
    zeros: bool = False,
) -> Split:
    """Each pair of records scored alone, in a partition of its own. A search
    returns nothing for a score of zero: with `zeros`, a pair whose fields
    can be compared is written with that score, as `compare` gives it."""
    modes = text_fields(fields)
    cosines = Cosines(model) if model and "semantic" in modes.values() else None
    index = finder(fields, 2 * len(rows), model, partitions=True)
    records = [
        {**side, "id": f"{at}-{name}", "pair": at}
        for at, pair in enumerate(rows)
        for name, side in zip("lr", pair, strict=True)
    ]
    index.add(records)
    texts = {record["id"]: {name: record.get(name) for name in modes} for record in records}
    if cosines is not None:
        cosines.embed(text for sides in texts.values() for text in sides.values() if text)
    pairs = []
    for at, (a, b) in enumerate(rows):
        left, right = f"{at}-l", f"{at}-r"
        report = index.search(records[2 * at], min_score=1e-12, limit=1, exhaustive=True)
        if report.matches:
            pairs.append(pair_row(report.matches[0], left, right, modes, texts, cosines))
            continue
        # Nothing above zero: the pair still belongs to the corpus.
        cosine = {
            name: cosines.of(a[name], b[name])
            for name, mode in modes.items()
            if mode == "semantic" and cosines and a.get(name) and b.get(name)
        }
        compared = {
            name
            for name in fields
            if present(a.get(name))
            and present(b.get(name))
            and (modes.get(name) != "semantic" or cosine.get(name) is not None)
        }
        score = 0.0 if zeros and compared else None
        unscored = [
            [score if name in compared else None, None, False, cosine.get(name)] for name in modes
        ]
        pairs.append([left, right, score, len(compared) / len(fields) if zeros else 0.0, unscored])
    return {"texts": texts}, pairs


def present(value: object) -> bool:
    return value is not None and (not isinstance(value, str) or bool(value.strip()))


def ror_pairs(path: Path, mode: Mode, model: str | None) -> Iterator[Split]:
    rows = [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]
    for split in ("train", "validation", "test"):
        chosen = [row for row in rows if row["split"] == split]
        header, pairs = alone(
            [({"text": row["left"]}, {"text": row["right"]}) for row in chosen],
            {"text": Text(mode=mode)},
            model,
        )
        header |= {
            "corpus": "ror_pairs",
            "variant": mode,
            "split": split,
            "protocol": "pairs",
            "fields": {"text": mode},
            "weight": 1,
            "floor": 0.0,
            "labels": [row["label"] for row in chosen],
            "family": [row["family"] for row in chosen],
        }
        yield header, pairs


def ror_names(path: Path, mode: Mode, model: str | None) -> Iterator[Split]:
    for split, records in load_splits(path).items():
        cosines = Cosines(model) if model and mode == "semantic" else None
        texts = {str(row): {"text": text} for row, _, text in records}
        index = finder({"text": Text(mode=mode)}, len(records), model)
        report = index.find(
            [{"id": row, "text": text} for row, _, text in records],
            min_score=0.5,
            limit=EVERY_PAIR,
        )
        if report.candidate_truncated or report.output_truncated:
            raise RuntimeError("the search was truncated; raise its limits")
        modes: dict[str, str] = {"text": mode}
        pairs = [
            pair_row(match, str(match.left_id), str(match.right_id), modes, texts, cosines)
            for match in report.matches
        ]
        header = {
            "corpus": "ror_names",
            "variant": mode,
            "split": split,
            "protocol": "removals",
            "fields": modes,
            "weight": 1,
            "floor": 0.5,
            "texts": texts,
            "entity": {str(row): entity for row, entity, _ in records},
        }
        yield header, pairs


def critical_schema(profile: str, embedded: bool) -> Fields:
    """The schema of a profile in `univo-testkit`. Without embeddings its
    semantic description gives no evidence, which leaving it out reproduces."""
    reject = Exact(conflict="reject")
    schemas: dict[str, Fields] = {
        "strings": {"text": Text()},
        "organizations": {"name": Text(), "domain": Exact(normalizer="hostname")},
        "products": {"name": Text(), "sku": reject},
        "configurations": {"service": reject, "environment": reject, "params": reject},
    }
    fields = schemas[profile]
    if embedded and profile != "strings":
        fields["description"] = Text(mode="semantic")
    return fields


def critical(mode: Mode, model: str | None) -> Iterator[Split]:
    cases = [json.loads(line) for line in CRITICAL.read_text(encoding="utf-8").splitlines()]
    cases = [case for case in cases if case["label"] in ("duplicate", "distinct")]
    cases = [case for case in cases if not case["constraint"]]
    # Profiles do not share a schema: every pair lists these fields, absent
    # ones as None, and the header gives each pair the size of its schema.
    names = {"text": "lexical", "name": "lexical", "description": "semantic"}
    if mode == "lexical":
        del names["description"]
    header: dict[str, Any] = {
        "corpus": "critical",
        "variant": mode,
        "split": "all",
        "protocol": "pairs",
        "fields": names,
        "weight": None,
        "floor": 0.0,
        "texts": {},
        "labels": [],
        "family": [],
        "weights": [],
    }
    pairs = []
    for profile in ("strings", "organizations", "products", "configurations"):
        fields = critical_schema(profile, embedded=mode == "semantic")
        chosen = [case for case in cases if case["profile"] == profile]
        if profile == "strings":
            rows = [({"text": case["left"]}, {"text": case["right"]}) for case in chosen]
        else:
            rows = [
                (
                    {key: case["left"][key] for key in fields if key in case["left"]},
                    {key: case["right"][key] for key in fields if key in case["right"]},
                )
                for case in chosen
            ]
        found, scored = alone(rows, fields, model if mode == "semantic" else None, zeros=True)
        modes = list(text_fields(fields))
        for row, case in zip(scored, chosen, strict=True):
            left, right = f"{case['case_id']}-l", f"{case['case_id']}-r"
            header["texts"][left] = found["texts"][row[0]]
            header["texts"][right] = found["texts"][row[1]]
            by_name = dict(zip(modes, row[4], strict=True))
            pairs.append([left, right, row[2], row[3], [by_name.get(name) for name in names]])
            header["labels"].append(case["label"] == "duplicate")
            header["family"].append(case["family"])
            header["weights"].append(len(fields))
    yield header, pairs


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--records", type=Path, required=True, help="record_datasets.py --cache")
    parser.add_argument("--ror", type=Path, required=True, help="pairs of build_quality_corpus.py")
    parser.add_argument("--model-path", required=True, help="the default model's directory")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--only", nargs="*", help="corpora to write, all by default")
    arguments = parser.parse_args()
    model = str(Path(arguments.model_path).resolve())
    arguments.output.mkdir(parents=True, exist_ok=True)

    def wanted(corpus: str) -> bool:
        return not arguments.only or corpus in arguments.only

    def splits() -> Iterator[Split]:
        for name in SCHEMAS:
            if wanted(name):
                yield from record_files(name, arguments.records, model)
        for mode in ("lexical", "semantic"):
            if wanted("ror_pairs"):
                yield from ror_pairs(arguments.ror, mode, model)
            if wanted("ror_names"):
                yield from ror_names(arguments.ror, mode, model)
            if wanted("critical"):
                yield from critical(mode, model)

    for header, pairs in splits():
        slug = "-".join(header["variant"].replace(",", "").split())
        path = arguments.output / f"{header['corpus']}--{slug}--{header['split']}.jsonl"
        with path.open("w", encoding="utf-8") as lines:
            lines.write(json.dumps(header, ensure_ascii=False) + "\n")
            for pair in pairs:
                lines.write(json.dumps(pair, ensure_ascii=False) + "\n")
        print(f"{header['corpus']}, {header['variant']}, {header['split']}: {len(pairs)} pairs")


if __name__ == "__main__":
    main()
