"""Tables given as records: the same results as their rows given as dicts."""

from __future__ import annotations

import datetime
import random
import struct
from collections.abc import Sequence
from typing import Any

import pytest
from univo import Exact, Finder, Schema, Text
from univo.errors import (
    DuplicateIdError,
    InvalidParameterError,
    InvalidRecordError,
    ResourceLimitError,
)

from ._arrow import Column, Producer, bits, numbers, table, texts, validity

NAMES = ["Northwind Traders", "Contoso", None, "Northwnd Traders", "contoso", "Élan Vital SARL"]
SCHEMA = Schema(id_field="id", fields={"name": Text(), "code": Exact()})


def rows(names: Sequence[str | None]) -> list[dict[str, object]]:
    return [{"id": i, "name": name, "code": i % 2 == 0} for i, name in enumerate(names)]


def columns(
    names: Sequence[str | None], format: str = "u", integers: str = "l"
) -> dict[str, Column]:
    count = len(names)
    even = [i % 2 == 0 for i in range(count)]
    return {
        "unused": Column("tdD", count, [None, bytes(4 * count)]),
        "id": numbers(integers, range(count)),
        "name": texts(names, format),
        "code": Column("b", count, [None, bits(even)], null_count=0),
    }


@pytest.mark.parametrize("format", ["u", "U", "vu"])
@pytest.mark.parametrize("integers", ["c", "C", "s", "S", "i", "I", "l", "L"])
def test_a_table_gives_the_report_of_its_rows(format: str, integers: str) -> None:
    producer = Producer(table(len(NAMES), columns(NAMES, format, integers)))
    finder = Finder(schema=SCHEMA)
    expected = finder.find(rows(NAMES), min_score=0.5)
    assert expected.total_matches == 7
    assert finder.find(producer, min_score=0.5) == expected
    assert producer.given == {"schema": 1, "array": 1, "stream": 1} == producer.released


def test_every_method_takes_a_table() -> None:
    finder = Finder(schema=SCHEMA)
    data = table(len(NAMES), columns(NAMES))
    assert finder.group(Producer(data)) == finder.group(rows(NAMES))
    assert finder.add(Producer(data)) == list(range(len(NAMES)))
    assert finder.upsert(Producer(data)) == list(range(len(NAMES)))
    assert finder.stats()["records"] == len(NAMES)


def test_batches_and_offsets_are_followed() -> None:
    names = [f"{random.Random(i).choice(NAMES)} {i % 700}" for i in range(3000)]
    whole = columns(names)
    first = table(1000, whole)
    # The rest by the offset of the table, then by those of its columns.
    second = table(1100, whole)
    second.offset = 1000
    third = table(900, columns(names))
    for column in third.children.values():
        column.length, column.offset = 900, 2100
    empty = table(0, {name: Column(c.format, 0, []) for name, c in whole.items()})
    for column in empty.children.values():
        column.buffers = [None] * (3 if column.format == "u" else 2)
    finder = Finder(schema=SCHEMA, threads=4)
    report = finder.find(Producer(first, empty, second, third))
    assert report.processed == 3000
    assert report == finder.find(rows(names))


def test_a_series_gives_whole_records() -> None:
    finder = Finder()
    names = [name for name in NAMES if name is not None]
    assert finder.find(Producer(texts(names))) == finder.find(names)
    with pytest.raises(InvalidRecordError) as caught:
        finder.find(Producer(texts(NAMES)))
    assert caught.value.record_index == 2
    with pytest.raises(InvalidParameterError, match="names of the columns to compare"):
        finder.find(Producer(table(len(NAMES), columns(NAMES))))


def test_nested_dictionary_and_list_columns() -> None:
    schema = Schema(fields={"address.city": Text(), "kind": Exact(), "tags": Exact(), "x": Exact()})
    cities = ["Lyon", None, "Paris", "lyon"]
    categories = texts(["a", "b", None])
    indexes = numbers("C", [1, 0, 2, 1])
    indexes.dictionary = categories
    items = numbers("i", [1, 2, 3, 1, 2])
    lists = Column("+l", 4, [validity([1, 1, None, 1]), struct.pack("=5i", 0, 2, 3, 3, 5)])
    lists.children = {"item": items}
    data = {
        "address": table(4, {"zip": numbers("l", [1] * 4), "city": texts(cities)}),
        "kind": indexes,
        "tags": lists,
        "x": numbers("f", [0.5, 1.5, None, 0.5]),
    }
    records = [
        {"address": {"city": city}, "kind": kind, "tags": tags, "x": x}
        for city, kind, tags, x in zip(
            cities,
            ["b", "a", None, "b"],
            [[1, 2], [3], None, [1, 2]],
            [0.5, 1.5, None, 0.5],
            strict=True,
        )
    ]
    finder = Finder(schema=schema)
    report = finder.find(Producer(table(4, data)), min_score=0.1)
    assert report == finder.find(records, min_score=0.1)
    assert [(m.left_id, m.right_id, m.score) for m in report.matches] == [(0, 3, 1.0)]


@pytest.mark.parametrize(
    ("column", "message"),
    [
        (Column("tdD", 2, [None, bytes(8)]), "`date`"),
        (Column("tsu:UTC", 2, [None, bytes(16)]), "`timestamp`"),
        (Column("d:10,2", 2, [None, bytes(32)]), "`decimal`"),
        (Column("e", 2, [None, bytes(4)]), "`Arrow e`"),
        (numbers("g", [1.0, float("nan")]), "NaN"),
        (numbers("L", [1, 2**63]), "64-bit"),
        (Column("u", 2, [None, struct.pack("=3i", 0, 1, 2), b"a\xff"]), "UTF-8"),
        (Column("u", 2, [None, struct.pack("=3i", 0, 9, 2), b"ab"]), "malformed"),
        (Column("u", 2, [None, struct.pack("=3i", 2, 1, 2), b"ab"]), "malformed"),
        (Column("u", 2, [None, struct.pack("=3i", -1, 1, 2), b"ab"]), "malformed"),
        (
            Column("vu", 2, [None, struct.pack("=i4sii", 20, b"abcd", 3, 0) * 2, bytes(8)]),
            "malformed",
        ),
        (Column("c", 2, [None, b"\x00\x07"], dictionary=texts(["a"])), "malformed"),
        (
            Column("+l", 2, [None, struct.pack("=3i", 0, 1, 9)], {"item": numbers("c", [1, 2])}),
            "malformed",
        ),
    ],
)
def test_values_that_cannot_be_read_are_refused(column: Column, message: str) -> None:
    finder = Finder(fields=["value"])
    if column.format in "gLc" or column.format == "+l":
        finder = Finder(schema=Schema(fields={"value": Exact()}))
    producer = Producer(table(2, {"value": column}))
    with pytest.raises(InvalidRecordError, match=message) as caught:
        finder.add(producer)
    assert caught.value.path == "value"
    assert caught.value.record_index in (0, 1)
    assert finder.stats()["records"] == 0
    assert producer.given == producer.released


@pytest.mark.parametrize(
    ("format", "width"),
    [("tdD", 4), ("tsu:", 8), ("ttu", 8), ("tDu", 8), ("d:10,2", 16), ("e", 2), ("w:3", 3)],
)
def test_nulls_of_types_that_are_not_read_are_missing_values(format: str, width: int) -> None:
    schema = Schema(fields={"name": Text(), "value": Exact()})
    names = ["Contoso", "contoso", "Initech"]

    def data(present: list[int | None]) -> Producer:
        column = Column(format, 3, [validity(present), bytes(3 * width)])
        return Producer(table(3, {"name": texts(names), "value": column}))

    nulls = [{"name": name, "value": None} for name in names]
    assert Finder(schema=schema).find(data([None] * 3)) == Finder(schema=schema).find(nulls)
    with pytest.raises(InvalidRecordError) as caught:
        Finder(schema=schema).find(data([None, None, 1]))
    assert caught.value.record_index == 2


def test_unions_have_no_validity() -> None:
    # The first buffer of a union holds its type codes: never read as bits.
    union = Column("+us:0", 2, [bytes(2)], {"a": numbers("i", [1, 2])})
    schema = Schema(fields={"value": Exact()})
    with pytest.raises(InvalidRecordError, match="Arrow") as caught:
        Finder(schema=schema).find(Producer(table(2, {"value": union})))
    assert caught.value.record_index == 0


@pytest.mark.parametrize("ids", ["ab", {"a": 1}, Producer(texts(["a"]))])
def test_remove_refuses_what_is_not_ids(ids: Any) -> None:
    if isinstance(ids, Producer):
        ids.columns = ("a",)  # type: ignore[attr-defined]
    finder = Finder(id_field="id", fields=["name"])
    finder.add([{"id": "a", "name": "Contoso"}])
    with pytest.raises(InvalidParameterError, match="iterable of IDs"):
        finder.remove(ids)
    assert finder.stats()["records"] == 1


def test_columns_shorter_than_their_table_are_refused() -> None:
    finder = Finder(fields=["value"])
    with pytest.raises(InvalidRecordError, match="malformed"):
        finder.add(Producer(table(3, {"value": texts(["a", "b"])})))


@pytest.mark.parametrize(
    "column",
    [
        Column("u", 2, [None]),
        Column("u", -1, [None, None, None]),
        Column("u", 2, [None, None, None]),
        Column("vu", 2, [None, None]),
        Column("+l", 2, [None, bytes(12)]),
        Column("u", 2, [None, bytes(12), None], dictionary=texts(["a"])),
    ],
)
def test_streams_that_are_wrong_are_refused(column: Column) -> None:
    producer = Producer(table(2, {"value": column}))
    with pytest.raises(RuntimeError, match="malformed Arrow data"):
        Finder(fields=["value"]).find(producer)
    assert producer.given == producer.released


def test_an_error_of_the_producer_is_reported() -> None:
    producer = Producer(table(len(NAMES), columns(NAMES)), error="the disk is gone")
    finder = Finder(schema=SCHEMA)
    with pytest.raises(RuntimeError, match="the disk is gone"):
        finder.add(producer)
    assert finder.stats()["records"] == 0
    assert producer.given == producer.released


def test_a_stream_is_read_once() -> None:
    producer = Producer(texts(["a", "b"]))  # Owns what the capsule points to.
    capsule = producer.__arrow_c_stream__()

    class Twice:
        columns = ("a",)

        def __arrow_c_stream__(self, requested_schema: object = None) -> object:
            return capsule

    Finder().find(Twice())
    with pytest.raises(ValueError, match="already consumed"):
        Finder().find(Twice())
    assert producer.given == producer.released


def test_a_table_without_a_column_of_the_schema_is_refused() -> None:
    data = columns(NAMES)
    del data["code"]
    with pytest.raises(InvalidParameterError, match="`code`"):
        Finder(schema=SCHEMA).find(Producer(table(len(NAMES), data)))


def test_an_empty_table_without_a_column_of_the_schema_is_refused() -> None:
    with pytest.raises(InvalidParameterError, match="`name`"):
        Finder(fields=["name"]).find(Producer(like=table(0, {"other": texts([])})))


def test_fields_of_the_same_name_are_refused() -> None:
    twins = table(2, {"city": texts(["Lyon", "Lyon"]), "town": texts(["Lyon", "Paris"])})
    twins.names = ["city", "city"]
    producer = Producer(table(2, {"address": twins}))
    with pytest.raises(InvalidRecordError, match="city"):
        Finder(fields=["address.city"]).find(producer)
    assert producer.given == producer.released


def test_errors_of_records_come_in_order() -> None:
    names: list[str | None] = [f"name {i}" for i in range(2000)]
    data = columns(names)
    data["id"] = numbers("l", [0 if i == 1500 else i for i in range(2000)])
    with pytest.raises(DuplicateIdError) as duplicate:
        Finder(schema=SCHEMA).add(Producer(table(2000, data)))
    assert duplicate.value.record_index == 1500
    data["id"] = numbers("l", [None if i == 1700 else i for i in range(2000)])
    with pytest.raises(InvalidRecordError) as invalid:
        Finder(schema=SCHEMA, max_records=1800).add(Producer(table(2000, data)))
    assert invalid.value.record_index == 1700
    with pytest.raises(ResourceLimitError):
        Finder(schema=SCHEMA, max_records=1700).add(Producer(table(2000, data)))


def test_a_series_that_cannot_be_exported_is_iterated() -> None:
    class Series(list[str]):
        def __arrow_c_stream__(self, requested_schema: object = None) -> object:
            raise ImportError("pyarrow")

    class Frame(Series):
        columns = ("a",)

    names = ["Contoso", "contoso"]
    assert Finder().find(Series(names)) == Finder().find(names)
    with pytest.raises(ImportError, match="pyarrow"):
        Finder().find(Frame(names))


# With the libraries themselves, where they are installed.

RECORDS: list[dict[str, Any]] = [
    {
        "id": f"r{i}",
        "name": NAMES[i % 6],
        "code": i % 3,
        "kind": "even" if i % 2 == 0 else "odd",
        "born": datetime.date(2000, 1, 1),
    }
    for i in range(1200)
]
FULL = Schema(
    id_field="id", partition_by=["kind"], fields={"name": Text(), "code": Exact(conflict="reject")}
)


def expected() -> Any:
    report = Finder(schema=FULL).find(RECORDS, limit=50)
    assert report.total_matches > 1000
    return report


def test_pyarrow() -> None:
    pa = pytest.importorskip("pyarrow")
    data = pa.Table.from_pylist(RECORDS)
    finder = Finder(schema=FULL)
    assert finder.find(data, limit=50) == expected()
    reader = pa.RecordBatchReader.from_batches(data.schema, data.to_batches(max_chunksize=77))
    assert finder.find(reader, limit=50) == expected()
    encoded = data.set_column(3, "kind", data["kind"].dictionary_encode())
    assert finder.find(encoded.slice(0), limit=50) == expected()
    # Rows made by Python code, which needs the interpreter while Univo reads.
    lazy = pa.RecordBatchReader.from_batches(
        data.schema, (batch for batch in data.to_batches(max_chunksize=500))
    )
    assert finder.find(lazy, limit=50) == expected()
    assert Finder().find(data["name"].drop_null()).processed == 1000


def test_polars() -> None:
    pl = pytest.importorskip("polars")
    data = pl.DataFrame(RECORDS)
    finder = Finder(schema=FULL)
    assert finder.find(data, limit=50) == expected()
    data = data.with_columns(pl.col("kind").cast(pl.Categorical))
    assert finder.find(data, limit=50) == expected()
    halves = pl.concat([data[:500], data[500:]], rechunk=False)
    assert finder.find(halves, limit=50) == expected()
    report = finder.find(data, limit=50)
    assert pl.DataFrame(report.matches)["left_id"].to_list() == [m.left_id for m in report.matches]
    assert Finder().find(data["name"].drop_nulls()).processed == 1000


def test_pandas() -> None:
    pd = pytest.importorskip("pandas")
    data = pd.DataFrame(RECORDS)
    names = [name for name in NAMES if name is not None]
    assert Finder().find(pd.Series(names)) == Finder().find(names)
    finder = Finder(schema=FULL)
    try:
        import pyarrow  # noqa: F401
    except ImportError:
        with pytest.raises(ImportError):
            finder.find(data)
        return
    # A missing text is NaN in pandas, and a missing value here.
    data["kind"] = data["kind"].astype("category")
    assert finder.find(data, limit=50) == expected()
    assert finder.find(data.set_index("code", drop=False), limit=50) == expected()
    report = finder.find(data, limit=50)
    assert list(pd.DataFrame(report.matches)["score"]) == [m.score for m in report.matches]


def test_a_pandas_series_of_dicts_is_its_dicts() -> None:
    pd = pytest.importorskip("pandas")
    # Exported, the integer would become the float beside it, and the veto be lost.
    schema = Schema(fields={"name": Text(), "code": Exact(conflict="reject")})
    records = [{"name": "Contoso", "code": 1}, {"name": "Contoso", "code": 1.0}]
    report = Finder(schema=schema).find(pd.Series(records))
    assert report == Finder(schema=schema).find(records)
    assert report.total_matches == 0
    # No dict has the key `code`: a missing value, not a missing column.
    records = [{"name": "Contoso"}, {"name": "contoso"}]
    report = Finder(schema=schema).find(pd.Series(records))
    assert report == Finder(schema=schema).find(records)
    assert report.total_matches == 1


def test_pandas_columns_the_schema_does_not_read() -> None:
    pd = pytest.importorskip("pandas")
    pytest.importorskip("pyarrow")
    # Values of several types have no Arrow type: exporting them fails.
    data = pd.DataFrame({"name": ["Contoso", "Initech", "contoso"], "mixed": ["1", 1, object()]})
    names = [{"name": name} for name in data["name"]]
    finder = Finder(fields=["name"])
    assert finder.find(data) == finder.find(names)
    assert Finder(fields=["0"]).find(data.set_axis([0, 1], axis=1)).total_matches == 1
    by_index = data.set_axis(pd.Index(["x", "y", "z"], name="key"))
    report = Finder(id_field="key", fields=["name"]).find(by_index)
    assert [(m.left_id, m.right_id) for m in report.matches] == [("x", "z")]
    with pytest.raises(InvalidParameterError, match="`nome`"):
        Finder(fields=["nome"]).find(data)


def test_duckdb() -> None:
    duckdb = pytest.importorskip("duckdb")
    pytest.importorskip("pyarrow")
    data = duckdb.sql(
        "select 'r' || i as id, 'Contoso ' || (i % 5000) as name, i % 3 as code, 'k' as kind "
        "from range(10000) t(i) order by i"
    )
    report = Finder(schema=FULL).find(data, min_score=1.0)
    assert report.processed == 10_000
    dicts = [
        {"id": f"r{i}", "name": f"Contoso {i % 5000}", "code": i % 3, "kind": "k"}
        for i in range(10_000)
    ]
    assert report == Finder(schema=FULL).find(dicts, min_score=1.0)
