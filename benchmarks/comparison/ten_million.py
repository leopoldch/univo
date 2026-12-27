"""One text field, up to 10,000,000 records with planted copies, read from files.

    python benchmarks/comparison/ten_million.py make names DIRECTORY [SEED]
    python benchmarks/comparison/ten_million.py make places DIRECTORY allCountries.zip
    python benchmarks/comparison/ten_million.py run TOOL DIRECTORY RECORDS [KEY=VALUE ...]

`make` writes files of 1,000,000 records: synthetic names, those measured with
seed 100 and the validation sample with 200, or every distinct name of more than
three characters of GeoNames (text_corpora.py says where from). One record in ten
copies another of its file, with one character changed, or the edits of
large_texts.py for places.

`run` prints the time, the peak memory of the process and the quality on the pairs
of copies. TOOL is `univo` (mode=edit or lexical, threshold), `goldenmatch` or
`rensa`, with the settings of large_texts.py. Each tool runs in its own
environment, with NumPy and PyArrow. Run one at a time, under a memory limit.
"""

from __future__ import annotations

import json
import random
import resource
import sys
import time
import zipfile
from multiprocessing import Pool
from pathlib import Path

import numpy as np
import pyarrow as pa
import pyarrow.parquet as pq
from large_texts import edited, goldenmatch, rensa
from scale import SYLLABLES

SHARD = 1_000_000
SHARDS = 10


def write(directory: Path, shard: int, texts: list[str], sources: list[int]) -> None:
    first = shard * SHARD
    rows = pa.array(range(first, first + len(texts)), pa.int64())
    entity = pa.array([first + source for source in sources], pa.int64())
    table = pa.table({"row": rows, "text": texts, "entity": entity})
    pq.write_table(table, directory / f"{shard:02}.parquet")


def make_names(task: tuple[Path, int, int]) -> None:
    directory, seed, shard = task
    rng = random.Random(seed + shard)
    texts: list[str] = []
    sources: list[int] = []
    while len(texts) < SHARD:
        if texts and rng.random() < 0.1:
            parent = rng.randrange(len(texts))
            letters = list(texts[parent])
            letters[rng.randrange(len(letters))] = rng.choice("aeiouxz")
            texts.append("".join(letters))
            sources.append(sources[parent])
            continue
        sources.append(len(texts))
        words = [
            "".join(rng.choice(SYLLABLES) for _ in range(rng.randint(2, 3)))
            for _ in range(rng.randint(2, 3))
        ]
        texts.append(" ".join(words) + f" {rng.randint(0, 999)}")
    write(directory, shard, texts, sources)


def make_places(directory: Path, archive: str) -> None:
    names = set()
    with zipfile.ZipFile(archive) as files, files.open("allCountries.txt") as rows:
        for row in rows:
            name = row.split(b"\t", 2)[1].decode().strip()
            if len(name) > 3:
                names.add(name)
    drawn = sorted(names)
    random.Random(1).shuffle(drawn)
    left = iter(drawn)
    rng = random.Random(1)
    for shard in range(SHARDS):
        texts: list[str] = []
        sources: list[int] = []
        while len(texts) < SHARD:
            if texts and rng.random() < 0.1:
                parent = rng.randrange(len(texts))
                texts.append(edited(texts[parent], rng))
                sources.append(sources[parent])
                continue
            place = next(left, None)
            if place is None:
                break
            sources.append(len(texts))
            texts.append(place)
        write(directory, shard, texts, sources)


def run(tool: str, directory: Path, records: int, settings: dict[str, str]) -> None:
    files = sorted(directory.glob("*.parquet"))[: -(-records // SHARD)]
    table = pa.concat_tables([pq.read_table(file) for file in files]).slice(0, records)
    entity = table["entity"].to_numpy()
    if tool == "univo":
        from univo import Finder, Schema, Text

        lexical = settings.get("mode", "edit") == "lexical"
        text = Text(mode="lexical" if lexical else "edit")
        schema = Schema(fields={"text": text}, id_field="row")
        rows = table.select(["row", "text"])
        start = time.perf_counter()
        finder = Finder(schema=schema, max_records=records)
        least = float(settings.get("threshold", 0.85))
        report = finder.find(rows, min_score=least, limit=2**32 - 1)
        found = pa.table(report)
        seconds = time.perf_counter() - start
        left, right = (found[name].to_numpy().astype(np.int64) for name in ("left_id", "right_id"))
    else:
        texts = table["text"].to_pylist()
        del table
        result = (
            rensa(texts, settings, "verify") if tool == "rensa" else goldenmatch(texts, settings)
        )
        seconds = result.seconds
        pairs = np.array(list(result.pairs or ()), dtype=np.int64).reshape(-1, 2)
        left, right = pairs[:, 0], pairs[:, 1]
    correct = int((entity[left] == entity[right]).sum())
    sizes = np.unique(entity, return_counts=True)[1]
    recall = correct / int((sizes * (sizes - 1) // 2).sum())
    precision = correct / max(1, len(left))
    row = {
        "tool": tool,
        "data": directory.name,
        "records": records,
        "settings": settings,
        "seconds": round(seconds, 2),
        "peak_mib": resource.getrusage(resource.RUSAGE_SELF).ru_maxrss // 1024,
        "pairs": len(left),
        "recall": round(recall, 4),
        "precision": round(precision, 4),
        "f1": round(2 * recall * precision / max(1e-9, recall + precision), 4),
    }
    print(json.dumps(row))


def main() -> int:
    match sys.argv[1:]:
        case ["make", "names", target, *seed]:
            directory = Path(target)
            directory.mkdir(parents=True, exist_ok=True)
            first = int(seed[0]) if seed else 100
            with Pool(5) as pool:
                pool.map(make_names, [(directory, first, shard) for shard in range(SHARDS)], 1)
        case ["make", "places", target, archive]:
            directory = Path(target)
            directory.mkdir(parents=True, exist_ok=True)
            make_places(directory, archive)
        case ["run", tool, target, records, *settings] if tool in ("univo", "goldenmatch", "rensa"):
            pairs = dict(setting.split("=", 1) for setting in settings)
            run(tool, Path(target), int(records), pairs)
        case _:
            print(__doc__, file=sys.stderr)
            return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
