"""Names and texts with planted duplicates, one text column, 100,000 to 1,000,000 records.

    large_texts.py TOOL DATA RECORDS

DATA is `names`, the synthetic company names of scale.py, or a file
`$UNIVO_BENCH_DATA/texts/DATA.txt` of one real text per line. One record in
ten is an edited copy of an earlier one: one character of a synthetic name,
one character in 25 of a real text, at least one.

Two measures, the same for every tool: pairs, found against those of one
family, and removals, the records flagged as repeating an earlier one, which
is all that Rensa's deduplicator returns. Real texts also hold duplicates of
their own, which count as errors for every tool.

Tools: univo-lex, univo-edit, univo-sem, semhash, string-grouper, goldenmatch (three
blocking passes, Levenshtein), rensa-dedup (its documented deduplicator),
rensa-rho (the batch pipeline of its published benchmark, which flags both
records of a pair) and rensa-verify (LSH candidates of its batch API, then
RapidFuzz). `SET` holds the settings, as NAME=VALUE joined by commas:
`threshold` for every tool, that of RapidFuzz for rensa-verify, `tokens`
(words or trigrams) and `bands` for Rensa, and `backend`, `passes` (joined by +)
and `skip_oversized` for GoldenMatch,
whose default changes above 750,000 records for a slower one: give `bucket`
there. `SEED=12` draws the validation sample, on which the settings are
chosen: real texts that the test, `SEED=7`, takes last, so that they share
none up to 100,000 news texts and 1,000,000 places. The joined news texts are
made of halves of all of them.
"""

from __future__ import annotations

import json
import os
import random
import resource
import sys
import time
from collections import defaultdict
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
from scale import SYLLABLES

Pairs = set[tuple[int, int]]
Settings = dict[str, str]
LETTERS = "abcdefghijklmnopqrstuvwxyz"
TEST, VALIDATION = 7, 12


@dataclass
class Found:
    """What a tool returns: pairs, or only the records it flags."""

    seconds: float
    pairs: Pairs | None = None
    removed: set[int] | None = None
    members: set[int] | None = None
    extra: dict[str, Any] = field(default_factory=dict)


def edited(text: str, rng: random.Random) -> str:
    letters = list(text)
    for _ in range(max(1, len(letters) // 25)):
        place = rng.randrange(len(letters))
        letter = rng.choice(LETTERS)
        kind = rng.random()
        if kind < 0.5:
            letters[place] = letter
        elif kind < 0.75 and len(letters) > 3:
            del letters[place]
        else:
            letters.insert(place, letter)
    return "".join(letters)


def corpus(data: str, count: int, seed: int) -> tuple[list[str], list[int]]:
    """The texts, and for each the first record of its family."""
    rng = random.Random(seed)
    lines: list[str] = []
    if data != "names":
        path = Path(os.environ.get("UNIVO_BENCH_DATA", "data"), "texts", f"{data}.txt")
        lines = path.read_text(encoding="utf8").split("\n")
        if seed == VALIDATION:
            random.Random(TEST).shuffle(lines)
            lines.reverse()
        else:
            rng.shuffle(lines)
    texts: list[str] = []
    family: list[int] = []
    used = 0
    for row in range(count):
        if texts and rng.random() < 0.1:
            parent = rng.randrange(len(texts))
            if data == "names":
                letters = list(texts[parent])
                letters[rng.randrange(len(letters))] = rng.choice("aeiouxz")
                texts.append("".join(letters))
            else:
                texts.append(edited(texts[parent], rng))
            family.append(family[parent])
            continue
        if data == "names":
            words = [
                "".join(rng.choice(SYLLABLES) for _ in range(rng.randint(2, 3)))
                for _ in range(rng.randint(2, 3))
            ]
            texts.append(" ".join(words) + f" {rng.randint(0, 999)}")
        else:
            if used == len(lines):
                raise SystemExit(f"{data}: only {used} texts")
            texts.append(lines[used])
            used += 1
        family.append(row)
    return texts, family


def univo(texts: list[str], settings: Settings, mode: str) -> Found:
    from univo import Finder, Schema, Text

    text = Text(mode=mode)  # type: ignore[arg-type]
    finder = Finder(
        schema=Schema(fields={"text": text}, id_field="row"),
        max_records=len(texts),
        max_semantic_comparisons=2**62,
    )
    if mode == "semantic":
        finder.find([{"row": 0, "text": "warm"}])
    start = time.perf_counter()
    report = finder.find(
        [{"row": row, "text": text} for row, text in enumerate(texts)],
        min_score=float(settings.get("threshold", 0.8)),
        limit=2**32 - 1,
    )
    ends = ((int(m.left_id), int(m.right_id)) for m in report.matches)
    pairs = {(min(pair), max(pair)) for pair in ends}
    return Found(time.perf_counter() - start, pairs)


def semhash(texts: list[str], settings: Settings) -> Found:
    from model2vec import StaticModel
    from semhash import SemHash

    model = StaticModel.from_pretrained(os.environ["MODEL"])
    start = time.perf_counter()
    records = [{"text": text, "row": str(row)} for row, text in enumerate(texts)]
    result = SemHash.from_records(records, columns=["text"], model=model).self_deduplicate(
        threshold=float(settings.get("threshold", 0.9))
    )
    pairs = set()
    for duplicate in result.filtered:
        left = int(duplicate.record["row"])
        for other, _ in duplicate.duplicates:
            right = int(other["row"])
            pairs.add((min(left, right), max(left, right)))
    return Found(time.perf_counter() - start, pairs)


def string_grouper(texts: list[str], settings: Settings) -> Found:
    import pandas as pd
    from string_grouper import match_strings

    start = time.perf_counter()
    matches = match_strings(pd.Series(texts), min_similarity=float(settings.get("threshold", 0.8)))
    ends = zip(matches["left_index"], matches["right_index"], strict=True)
    pairs = {(int(left), int(right)) for left, right in ends if left < right}
    return Found(time.perf_counter() - start, pairs)


def goldenmatch(texts: list[str], settings: Settings) -> Found:
    # Each run is independent: nothing kept in the home directory.
    os.environ["GOLDENMATCH_AUTOCONFIG_MEMORY"] = "0"
    import goldenmatch as gm
    import pyarrow as pa
    from goldenmatch.config import schemas as gs

    start = time.perf_counter()
    keys = [
        gs.BlockingKeyConfig(fields=["name"], transforms=["lowercase", key])
        for key in settings.get("passes", "first_token+last_token+substring:0:8").split("+")
    ]
    compared = gs.MatchkeyField(
        field="name", scorer="levenshtein", weight=1.0, transforms=["lowercase", "strip"]
    )
    rule = gs.MatchkeyConfig(
        name="name",
        type="weighted",
        threshold=float(settings.get("threshold", 0.85)),
        fields=[compared],
    )
    blocking = gs.BlockingConfig(
        strategy="multi_pass",
        keys=keys[:1],
        passes=keys,
        # Blocks of more than 5,000 records, such as that of an empty key.
        skip_oversized=settings.get("skip_oversized") == "true",
    )
    config = gs.GoldenMatchConfig(blocking=blocking, matchkeys=[rule])
    options = {"backend": settings["backend"]} if "backend" in settings else {}
    result = gm.dedupe_df(pa.table({"name": texts}), config=config, **options)
    clusters = [sorted(cluster["members"]) for cluster in result.clusters.values()]
    found = Found(0.0, extra={"largest_cluster": max(map(len, clusters), default=0)})
    if sum(len(cluster) ** 2 for cluster in clusters) < 60_000_000:
        found.pairs = {
            (left, right)
            for cluster in clusters
            for place, left in enumerate(cluster)
            for right in cluster[place + 1 :]
        }
    else:
        # Over-merged clusters hold too many pairs to list.
        found.removed = {row for cluster in clusters for row in cluster[1:]}
        found.members = {row for cluster in clusters if len(cluster) > 1 for row in cluster}
    found.seconds = time.perf_counter() - start
    return found


def rensa(texts: list[str], settings: Settings, pipeline: str) -> Found:
    from rensa import RMinHash, RMinHashDeduplicator, RMinHashLSH

    if pipeline == "verify":
        import numpy as np
        from rapidfuzz import distance, process

    start = time.perf_counter()
    bands = int(settings.get("bands", 8))
    trigrams = settings.get("tokens", "words") == "trigrams"

    def tokens(text: str) -> list[str]:
        if trigrams:
            return [text[at : at + 3] for at in range(max(1, len(text) - 2))]
        return text.split()

    if pipeline == "dedup":
        kept = RMinHashDeduplicator(
            threshold=float(settings.get("threshold", 0.8)), num_perm=128, use_lsh=True
        ).add_pairs((str(row), tokens(text)) for row, text in enumerate(texts))
        removed = {row for row, keep in enumerate(kept) if not keep}
        return Found(time.perf_counter() - start, removed=removed)

    index = RMinHashLSH(threshold=0.8, num_perm=128, num_bands=bands)
    if pipeline == "rho":
        matrix = RMinHash.digest_matrix_from_token_sets_rho(list(map(tokens, texts)), 128, 42)
        flags = index.query_duplicate_flags_matrix_one_shot(matrix)
        members = {row for row, flag in enumerate(flags) if flag}
        return Found(time.perf_counter() - start, members=members)

    pairs: Pairs = set()
    candidates = 0
    for first in range(0, len(texts), 50_000):
        hashes = RMinHash.from_token_sets(
            [tokens(text) for text in texts[first : first + 50_000]], 128, 42
        )
        index.insert_many(hashes, start_key=first)
        left, right = [], []
        for row, others in enumerate(index.query_all(hashes), first):
            for other in others:
                if other < row:
                    left.append(other)
                    right.append(row)
        candidates += len(left)
        if left:
            scores = process.cpdist(
                [texts[row] for row in left],
                [texts[row] for row in right],
                scorer=distance.Levenshtein.normalized_similarity,
                score_cutoff=float(settings.get("threshold", 0.8)),
                dtype=np.float32,
                workers=-1,
            )
            pairs.update((left[at], right[at]) for at in np.nonzero(scores)[0].tolist())
    return Found(time.perf_counter() - start, pairs, extra={"candidates": candidates})


def quality(correct: int, found: int, true: int) -> dict[str, float]:
    return {
        "recall": round(correct / max(1, true), 4),
        "precision": round(correct / max(1, found), 4),
        "f1": round(2 * correct / max(1, found + true), 4),
    }


def main() -> int:
    tool, data, count = sys.argv[1], sys.argv[2], int(sys.argv[3])
    settings = dict(item.split("=") for item in os.environ.get("SET", "").split(",") if item)
    texts, family = corpus(data, count, int(os.environ.get("SEED", 7)))
    if tool.startswith("univo"):
        modes = {"univo-lex": "lexical", "univo-edit": "edit", "univo-sem": "semantic"}
        found = univo(texts, settings, modes[tool])
    elif tool.startswith("rensa"):
        found = rensa(texts, settings, tool.removeprefix("rensa-"))
    else:
        tools = {
            "semhash": semhash,
            "string-grouper": string_grouper,
            "goldenmatch": goldenmatch,
        }
        found = tools[tool](texts, settings)
    peak = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss // 1024

    families: dict[int, list[int]] = defaultdict(list)
    for row, first in enumerate(family):
        families[first].append(row)
    line: dict[str, Any] = {
        "data": data,
        "tool": tool,
        "records": count,
        "settings": settings,
        "seconds": round(found.seconds, 3),
        "peak_rss_mib": peak,
        **found.extra,
    }
    if found.pairs is not None:
        true = sum(len(rows) * (len(rows) - 1) // 2 for rows in families.values())
        correct = sum(family[left] == family[right] for left, right in found.pairs)
        line["pairs"] = quality(correct, len(found.pairs), true)
        found.removed = {right for _, right in found.pairs}
        found.members = {row for pair in found.pairs for row in pair}
    if found.removed is not None:
        later = {row for row, first in enumerate(family) if first != row}
        line["removals"] = quality(len(found.removed & later), len(found.removed), len(later))
    if found.members is not None:
        members = {row for rows in families.values() if len(rows) > 1 for row in rows}
        line["members"] = quality(len(found.members & members), len(found.members), len(members))
    print(json.dumps(line), flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
