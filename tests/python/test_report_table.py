"""A report as an object, whose matches are made when read, and as a table."""

from __future__ import annotations

import copy
import dataclasses
import gc
import pickle
import threading
from typing import Any

import pytest
from univo import Exact, Finder, InvalidParameterError, Match, Report, Schema, Text

NAMES = ["Northwind Traders", "Contoso", None, "Northwnd Traders", "CONTOSO", "Élan Vital SARL"]
SCHEMA = Schema(id_field="id", fields={"name": Text(), "address.code": Exact()})


def records(count: int, prefix: str | None = "r") -> list[dict[str, object]]:
    return [
        {
            "id": i if prefix is None else f"{prefix}{i}",
            "name": NAMES[i % 6],
            "address": {"code": i % 4},
        }
        for i in range(count)
    ]


def people() -> list[dict[str, object]]:
    from .test_weights import people

    return people(400)[0]


def reports() -> dict[str, Report]:
    finder = Finder(schema=SCHEMA)
    finder.add(records(60))
    linked = Finder(schema=SCHEMA).link(records(30, None), records(30))
    schema = Schema(id_field="id", fields={"name": Text(), "born": Text(), "city": Text()})
    return {
        "find": Finder(schema=SCHEMA).find(records(60), min_score=0.4),
        "link": linked,
        "search": finder.search({"id": "q", "name": "Contoso"}, min_score=0.1, limit=1000),
        "decision": finder.check_or_add({"id": "new", "name": "Contoso"}).report,
        "probability": Finder(schema=schema).find(people(), min_probability=0.5),
        "positions": Finder().find(["Contoso", "contoso", "Initech"]),
    }


def expected_rows(report: Report) -> list[dict[str, Any]]:
    weighed = {"probability", "weight", "field_weights"} if report.weights is None else set()
    return [
        {name: value for name, value in dataclasses.asdict(match).items() if name not in weighed}
        for match in report.matches
    ]


@pytest.mark.parametrize("name", ["find", "link", "search", "decision", "probability", "positions"])
def test_a_table_holds_the_attributes_of_each_match(name: str) -> None:
    pa = pytest.importorskip("pyarrow")
    report = reports()[name]
    table = pa.table(report)
    table.validate(full=True)
    assert table.to_pylist() == expected_rows(report)
    assert table.num_rows == len(report.matches) > 0
    names = [field.name for field in dataclasses.fields(Match)]
    assert table.column_names == names[: None if report.weights else 8]
    # As often as asked, before or after the matches were read.
    assert pa.table(report) == table


def test_a_table_of_several_batches() -> None:
    pa = pytest.importorskip("pyarrow")
    finder = Finder(schema=SCHEMA)
    same = [{"id": i, "name": "Contoso"} for i in range(400)]
    report = finder.find(same, limit=2**32 - 1)
    reader = pa.RecordBatchReader.from_stream(report)
    first = reader.read_next_batch()
    pairs = [(m.left_id, m.right_id) for m in report.matches]
    # Batches live without the report, the Finder or the reader.
    rest = list(reader)
    del report, finder, reader
    gc.collect()
    table = pa.Table.from_batches([first, *rest])
    table.validate(full=True)
    assert len(rest) == 1
    assert list(zip(*(table[c].to_pylist() for c in ("left_id", "right_id")), strict=True)) == pairs
    assert len(pairs) == 79_800


def test_a_table_without_matches_has_the_same_types() -> None:
    pa = pytest.importorskip("pyarrow")
    text, integer = pa.large_string(), pa.int64()

    def types(report: Report) -> list[object]:
        assert report.total_matches == 0
        return list(pa.table(report).schema.types[:2])

    finder = Finder(schema=SCHEMA)
    assert types(finder.find([])) == [integer, integer]
    assert types(finder.find(records(1))) == [text, text]
    assert types(finder.find(records(1, None))) == [integer, integer]
    assert types(finder.link(records(1), [{"id": 5, "name": "Initech"}])) == [text, integer]
    assert types(finder.link([{"id": 5, "name": "Initech"}], records(1))) == [integer, text]
    finder.add(records(1))
    assert types(finder.search({"id": 7, "name": "Initech"})) == [integer, text]
    full = pa.table(finder.find(records(12))).schema
    assert pa.table(finder.find(records(1))).schema == full


def test_univo_reads_the_table_of_a_report() -> None:
    report = Finder(schema=SCHEMA).find(records(12))
    schema = Schema(id_field="left_id", fields={"kind": Text(), "field_scores.name": Exact()})
    again = Finder(schema=schema).find(Finder(schema=SCHEMA).find(records(12), limit=1))
    assert (again.processed, report.matches[0].left_id) == (1, "r0")
    columns = Schema(fields={"right_id": Exact(), "score": Exact(), "reasons": Exact()})
    dicts = [
        {"right_id": m.right_id, "score": m.score, "reasons": m.reasons} for m in report.matches
    ]
    finder = Finder(schema=columns)
    assert finder.find(report, min_score=0.3) == finder.find(dicts, min_score=0.3)


def test_ids_of_two_types_have_no_column() -> None:
    mixed = [
        {"id": 1, "name": "Contoso"},
        {"id": "1", "name": "Contoso"},
        {"id": 2, "name": "Contoso"},
    ]
    report = Finder(schema=SCHEMA).find(mixed)
    with pytest.raises(InvalidParameterError, match="matches"):
        report.__arrow_c_stream__()
    assert len(report.matches) == 3


def test_a_report_is_the_object_it_was() -> None:
    def make() -> Report:
        return Finder(schema=SCHEMA).find(records(12))

    report = make()
    assert report == make()
    assert report.matches is report.matches
    assert isinstance(report.matches, tuple)
    assert repr(make()) == repr(report)
    assert repr(report).startswith("Report(matches=(Match(left_id='r0'")
    assert "matches" in dir(make())
    assert "_found" not in dir(make())
    assert dataclasses.asdict(make()) == dataclasses.asdict(report)
    assert dataclasses.replace(make(), processed=0).matches == report.matches
    with pytest.raises(dataclasses.FrozenInstanceError):
        make().matches = ()  # type: ignore[misc]
    with pytest.raises(AttributeError, match="'Report' object has no attribute 'match'"):
        make().match  # type: ignore[attr-defined]  # noqa: B018


def test_a_copy_keeps_the_matches_but_is_no_table() -> None:
    report = Finder(schema=SCHEMA).find(records(12))
    copies = [pickle.loads(pickle.dumps(report)), copy.copy(report), copy.deepcopy(report)]
    for other in copies:
        assert other == report
        with pytest.raises(InvalidParameterError, match="not a copy"):
            other.__arrow_c_stream__()
    report.__arrow_c_stream__()  # A stream nobody reads is freed.


def test_threads_reading_a_report_together_get_one_tuple() -> None:
    report = Finder(schema=SCHEMA).find(records(200), limit=5000)
    start, found = threading.Barrier(4), []

    def read() -> None:
        start.wait()
        found.append(report.matches)

    threads = [threading.Thread(target=read) for _ in range(4)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    assert len(found) == 4
    assert all(matches is found[0] for matches in found)


def test_other_libraries_read_a_report() -> None:
    report = Finder(schema=SCHEMA).find(records(60))
    scores = [match.score for match in report.matches]
    pl = pytest.importorskip("polars")
    frame = pl.DataFrame(report)
    assert frame["score"].to_list() == scores
    assert frame.equals(pl.DataFrame(pl.DataFrame(report.matches)[:, :8]))
    duckdb = pytest.importorskip("duckdb")
    pytest.importorskip("pyarrow")
    assert duckdb.sql("select score from report").fetchall() == [(score,) for score in scores]
    pd = pytest.importorskip("pandas")
    if hasattr(pd.DataFrame, "from_arrow"):
        assert list(pd.DataFrame.from_arrow(report)["score"]) == scores
