"""Persons of six fields with planted duplicates, 100,000 to 1,000,000 records.

    large_persons.py TOOL RECORDS [link]

First names, surnames, places and their frequencies come from the record
datasets `historical_50k` and `febrl3` (benchmarks/records), with a synthetic
tail of surnames. One record in five copies an earlier one and damages one to
three of its fields.

Times go from a PyArrow table in memory, which every tool reads, to the
result in Python. The import of the tool is not in them: `import_seconds`
gives it apart. Tools, with `threshold` set through
`SET`, as NAME=VALUE joined by commas:

- `univo`: `find` by probability; the IDs are read from the report as an Arrow
  table, as those of Splink from its DuckDB relation. `output=matches` reads
  them from `report.matches` instead, as the results published until
  2026-12-26 do;
- `splink`: comparisons and training of its historical_50k example, eight
  blocking rules; `max_pairs` sets the sample its u probabilities use;
- `goldenmatch`: zero configuration; `goldenmatch-fields`: a weighted score
  over the fields, with the blocking rules given to Splink;
  `goldenmatch-learned`: its own probabilistic configuration. `backend` is
  its scoring backend, such as `bucket`.

`exact` names the fields each of them compares by equality instead of its
comparison for texts, joined by `+`, such as `exact=email`: `Exact()` of Univo,
`ExactMatch` of Splink, the scorer `exact` of GoldenMatch. `schema=suggested`
gives Univo the fields of `suggest_schema`, whose time is counted. `drop`
leaves out blocking rules of Splink and GoldenMatch, by their place in
`BLOCKING` from 0, such as `drop=0+5`.

GoldenMatch returns clusters: the pairs counted are all those inside them.

With `link`, the records at even places are one source and the others another,
and each tool looks for the pairs across them: `link` of Univo, `link_only` of
Splink. GoldenMatch deduplicates both sources together and the pairs across
them are kept, as its command line does with `--across-files-only`: its
`match_df` reads one blocking key at a time, 551 s for 100,000 records
against 1.3 s.
`SEED=12` draws the validation sample, on which thresholds are chosen.
"""

from __future__ import annotations

import json
import os
import random
import resource
import sys
import time
from collections import Counter
from collections.abc import Iterable, Iterator
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
from scale import SYLLABLES

DATA = Path(os.environ.get("UNIVO_BENCH_DATA", "data"))
COLUMNS = ["first_name", "surname", "dob", "postcode", "city", "email"]
BLOCKING: list[tuple[str, ...]] = [
    ("first_name", "surname"),
    ("surname", "dob"),
    ("first_name", "dob"),
    ("postcode", "first_name"),
    ("postcode", "surname"),
    ("dob", "city"),
    ("postcode", "dob"),
    ("email",),
]
ORIGINALS = 200_000
Row = list[str | None]
Settings = dict[str, str]
# Correct pairs, pairs found, and what else the tool tells.
Found = tuple[float, int, int, dict[str, Any]]


def vocabulary() -> tuple[list[str], list[str], list[str]]:
    first: list[str] = []
    last: list[str] = []
    places: list[str] = []
    for name, *keys in (
        ("historical_50k", "first_name", "surname", "birth_place"),
        ("febrl3", "given_name", "surname", "suburb"),
    ):
        with (DATA / "records" / f"{name}.jsonl").open(encoding="utf8") as lines:
            for line in lines:
                record = json.loads(line)
                for values, key in zip((first, last, places), keys, strict=True):
                    if record.get(key):
                        values.append(record[key].lower())
    return first, last, places


def typo(rng: random.Random, text: str | None) -> str | None:
    if not text:
        return text
    at = rng.randrange(len(text))
    kind = rng.random()
    letter = rng.choice("0123456789" if text[at].isdigit() else "abcdefghijklmnopqrstuvwxyz")
    if kind < 0.4:
        return text[:at] + letter + text[at + 1 :]
    if kind < 0.6:
        return text[:at] + text[at + 1 :]
    if kind < 0.8:
        return text[:at] + letter + text[at:]
    return text[:at] + text[at + 1 : at + 2] + text[at : at + 1] + text[at + 2 :]


def postcode(rng: random.Random) -> str:
    area = rng.choice("ABCDEGHKLMNPRSTW") + rng.choice("ABDEHLNORSTY")
    outward = f"{area}{rng.randint(1, 40)}"
    inward = f"{rng.randint(1, 9)}{rng.choice('ABDEFGHJ')}{rng.choice('LNPQRSTUWXYZ')}"
    return f"{outward} {inward}"


def email(rng: random.Random, first: str | None, last: str | None) -> str:
    name = f"{(first or 'x').split()[0]}.{(last or 'x').split()[0]}{rng.randint(1, 999)}"
    hosts = ("gmail.com", "yahoo.com", "hotmail.com", "orange.fr", "example.org")
    return f"{name}@{rng.choice(hosts)}"


def damaged(rng: random.Random, original: Row, places: list[str]) -> Row:
    row = list(original)
    for column in rng.sample(range(6), rng.choice((1, 1, 2, 2, 3))):
        kind = rng.random()
        if kind < 0.25:
            row[column] = None
        elif kind < 0.8:
            row[column] = typo(rng, row[column])
        elif column == 0 and row[0]:
            row[0] = row[0][0]
        elif column == 3:
            row[3] = postcode(rng)
        elif column == 5:
            row[5] = email(rng, row[0], row[1])
        elif column == 4:
            row[4] = rng.choice(places)
        else:
            row[column] = typo(rng, typo(rng, row[column]))
    return row


def persons(count: int, seed: int) -> Iterator[tuple[Row, int]]:
    """Rows and their person, one at a time; only some originals are kept."""
    firsts, lasts, places = vocabulary()
    rng = random.Random(seed)
    originals: list[tuple[int, Row]] = []
    for number in range(count):
        if originals and rng.random() < 0.2:
            person, original = originals[rng.randrange(len(originals))]
            yield damaged(rng, original, places), person
            continue
        if rng.random() < 0.7:
            last = rng.choice(lasts)
        else:
            last = "".join(rng.choice(SYLLABLES) for _ in range(rng.randint(2, 4)))
        first = rng.choice(firsts)
        born = f"{rng.randint(1930, 2008)}-{rng.randint(1, 12):02}-{rng.randint(1, 28):02}"
        code = postcode(rng)
        place = rng.choice(places)
        row: Row = [first, last, born, code, place, None]
        if rng.random() < 0.8:
            row[5] = email(rng, first, last)
        if len(originals) < ORIGINALS:
            originals.append((number, row))
        else:
            originals[rng.randrange(ORIGINALS)] = (number, row)
        yield row, number


def table(count: int, seed: int) -> Any:
    """The table of `count` persons, written once under `$UNIVO_BENCH_DATA`."""
    import pyarrow as pa
    import pyarrow.parquet as pq

    path = DATA / "persons" / f"{count}-seed{seed}.parquet"
    if not path.exists():
        columns: list[list[str | None]] = [[] for _ in COLUMNS]
        people = []
        for row, person in persons(count, seed):
            for column, value in zip(columns, row, strict=True):
                column.append(value)
            people.append(person)
        fields = {
            name: pa.array(column, pa.string())
            for name, column in zip(COLUMNS, columns, strict=True)
        }
        path.parent.mkdir(parents=True, exist_ok=True)
        ids = pa.array(range(count), pa.int64())
        pq.write_table(
            pa.table({"id": ids, **fields, "person": pa.array(people, pa.int64())}), path
        )
    return pq.read_table(path)


def count_pairs(pairs: Iterable[tuple[int, int]], person: list[int]) -> tuple[int, int]:
    distinct = {(min(pair), max(pair)) for pair in pairs}
    return sum(person[left] == person[right] for left, right in distinct), len(distinct)


def exact_fields(settings: Settings) -> set[str]:
    named = {name for name in settings.get("exact", "").split("+") if name}
    if unknown := named - set(COLUMNS):
        raise SystemExit(f"exact: unknown fields {sorted(unknown)}")
    return named


def blocking_rules(settings: Settings) -> list[tuple[str, ...]]:
    dropped = {int(place) for place in settings.get("drop", "").split("+") if place}
    return [rule for place, rule in enumerate(BLOCKING) if place not in dropped]


def univo(sources: list[Any], person: list[int], settings: Settings) -> Found:
    start = time.perf_counter()
    from univo import Exact, Finder, Schema, Text, suggest_schema

    imported = time.perf_counter() - start
    start = time.perf_counter()
    exact = exact_fields(settings)
    if settings.get("schema") == "suggested":
        import pyarrow as pa

        schema = suggest_schema(pa.concat_tables(sources)).schema
    else:
        schema = Schema(
            fields={c: Exact() if c in exact else Text(mode="lexical") for c in COLUMNS},
            id_field="id",
        )
    finder = Finder(
        schema=schema,
        max_records=sum(rows.num_rows for rows in sources),
    )
    threshold = float(settings.get("threshold", 0.9))
    if len(sources) == 2:
        report = finder.link(*sources, limit=2**32 - 1, min_probability=threshold)
    else:
        report = finder.find(sources[0], limit=2**32 - 1, min_probability=threshold)
    if settings.get("output") == "matches":
        pairs = [(int(match.left_id), int(match.right_id)) for match in report.matches]
    else:
        import pyarrow as pa

        found = pa.table(report)
        pairs = list(
            zip(*(found[side].to_pylist() for side in ("left_id", "right_id")), strict=True)
        )
    seconds = time.perf_counter() - start
    return (
        seconds,
        *count_pairs(pairs, person),
        {
            "candidates": report.candidates,
            "import_seconds": round(imported, 3),
        },
    )


def splink(sources: list[Any], person: list[int], settings: Settings) -> Found:
    start = time.perf_counter()
    import splink.comparison_library as cl
    from splink import DuckDBAPI, Linker, SettingsCreator, block_on

    imported = time.perf_counter() - start
    start = time.perf_counter()
    api = DuckDBAPI()
    exact = exact_fields(settings)
    comparisons = {
        "first_name": cl.NameComparison("first_name").configure(term_frequency_adjustments=True),
        "surname": cl.NameComparison("surname").configure(term_frequency_adjustments=True),
        "dob": cl.DateOfBirthComparison("dob", input_is_string=True),
        "postcode": cl.PostcodeComparison("postcode"),
        "city": cl.ExactMatch("city").configure(term_frequency_adjustments=True),
        "email": cl.EmailComparison("email"),
    }
    for name in exact - {"city"}:
        comparisons[name] = cl.ExactMatch(name).configure(term_frequency_adjustments=True)
    model = SettingsCreator(
        unique_id_column_name="id",
        link_type="link_only" if len(sources) == 2 else "dedupe_only",
        blocking_rules_to_generate_predictions=[
            block_on(*rule) for rule in blocking_rules(settings)
        ],
        comparisons=list(comparisons.values()),
    )
    tables = [api.register(rows) for rows in sources]
    linker = Linker(tables if len(tables) == 2 else tables[0], model)
    linker.training.estimate_probability_two_random_records_match(
        [block_on("first_name", "surname", "dob"), block_on("email"), block_on("dob", "postcode")],
        recall=0.8,
    )
    linker.training.estimate_u_using_random_sampling(
        max_pairs=float(settings.get("max_pairs", 1e6))
    )
    for rule in (("first_name", "surname"), ("dob",)):
        linker.training.estimate_parameters_using_expectation_maximisation(
            block_on(*rule), estimate_without_term_frequencies=True
        )
    predicted = linker.inference.predict(
        threshold_match_probability=float(settings.get("threshold", 0.9))
    )
    pairs = predicted.as_duckdbpyrelation().project("id_l, id_r").fetchall()
    seconds = time.perf_counter() - start
    return seconds, *count_pairs(pairs, person), {"import_seconds": round(imported, 3)}


def goldenmatch(sources: list[Any], person: list[int], settings: Settings, mode: str) -> Found:
    # Each run is independent: nothing kept in the home directory.
    os.environ["GOLDENMATCH_AUTOCONFIG_MEMORY"] = "0"
    start = time.perf_counter()
    import goldenmatch as gm
    from goldenmatch.config import schemas as gs
    from goldenmatch.core._native_loader import summarize_native_dispatch
    from goldenmatch.core.autoconfig import auto_configure_probabilistic_df

    imported = time.perf_counter() - start
    start = time.perf_counter()
    if len(sources) == 2:
        import pyarrow as pa

        ids = [record for rows in sources for record in rows["id"].to_pylist()]
        both = pa.concat_tables(sources).select(COLUMNS)
    else:
        both = sources[0].select(COLUMNS)
    config = None
    exact = exact_fields(settings)
    if mode == "learned":
        config = auto_configure_probabilistic_df(both)
    elif mode == "fields":
        keys = [
            gs.BlockingKeyConfig(fields=list(rule), transforms=["lowercase"])
            for rule in blocking_rules(settings)
        ]
        compared = [
            gs.MatchkeyField(
                field=name,
                scorer="exact" if name in exact else scorer,
                weight=weight,
                transforms=["lowercase", "strip"],
            )
            for name, scorer, weight in (
                ("first_name", "jaro_winkler", 1.0),
                ("surname", "jaro_winkler", 1.0),
                ("dob", "levenshtein", 1.0),
                ("postcode", "levenshtein", 1.0),
                ("city", "jaro_winkler", 0.5),
                ("email", "levenshtein", 1.0),
            )
        ]
        rule = gs.MatchkeyConfig(
            name="person",
            type="weighted",
            threshold=float(settings.get("threshold", 0.8)),
            fields=compared,
        )
        blocking = gs.BlockingConfig(strategy="multi_pass", keys=keys, passes=keys)
        config = gs.GoldenMatchConfig(blocking=blocking, matchkeys=[rule])
    options = {"backend": settings["backend"]} if "backend" in settings else {}
    clusters = gm.dedupe_df(both, config=config, **options).clusters
    extra = {"import_seconds": round(imported, 3)}
    if len(sources) == 2:
        first = sources[0].num_rows
        pairs = [
            (ids[left], ids[right])
            for cluster in clusters.values()
            for left in cluster["members"]
            if left < first
            for right in cluster["members"]
            if right >= first
        ]
        seconds = time.perf_counter() - start
        extra["native_kernels"] = summarize_native_dispatch().hot_path_native
        return seconds, *count_pairs(pairs, person), extra
    seconds = time.perf_counter() - start
    correct = found = largest = 0
    # Counted, not listed: over-merged clusters hold too many pairs.
    for cluster in clusters.values():
        members = cluster["members"]
        largest = max(largest, len(members))
        found += len(members) * (len(members) - 1) // 2
        same = Counter(person[row] for row in members).values()
        correct += sum(size * (size - 1) // 2 for size in same)
    native = summarize_native_dispatch().hot_path_native
    return seconds, correct, found, {**extra, "largest_cluster": largest, "native_kernels": native}


def main() -> int:
    tool, count = sys.argv[1], int(sys.argv[2])
    settings = dict(item.split("=") for item in os.environ.get("SET", "").split(",") if item)
    rows = table(count, int(os.environ.get("SEED", 11)))
    person = rows["person"].to_pylist()
    linking = "link" in sys.argv[3:]
    rows = rows.select(["id", *COLUMNS])
    sources = [rows]
    if linking:
        import pyarrow as pa

        places = pa.array(range(count), pa.int64())
        sources = [rows.take(places[side::2]) for side in (0, 1)]
    if tool == "univo":
        seconds, correct, found, extra = univo(sources, person, settings)
    elif tool == "splink":
        seconds, correct, found, extra = splink(sources, person, settings)
    else:
        mode = tool.removeprefix("goldenmatch").removeprefix("-")
        seconds, correct, found, extra = goldenmatch(sources, person, settings, mode)
    true = sum(size * (size - 1) // 2 for size in Counter(person).values())
    if linking:
        # A record is at the place of its ID.
        other = Counter(person[1::2])
        true = sum(size * other[who] for who, size in Counter(person[::2]).items())
    line = {
        "data": "persons, linked" if linking else "persons",
        "tool": tool,
        "records": count,
        "settings": settings,
        "seconds": round(seconds, 2),
        "peak_rss_mib": resource.getrusage(resource.RUSAGE_SELF).ru_maxrss // 1024,
        "pairs": {
            "recall": round(correct / max(1, true), 4),
            "precision": round(correct / max(1, found), 4),
            "f1": round(2 * correct / max(1, found + true), 4),
        },
        **extra,
    }
    print(json.dumps(line), flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
