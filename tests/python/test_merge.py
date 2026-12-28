"""Finder.merge: one record proposed for each group, with the source of each value."""

import copy
import datetime
from collections.abc import Iterator
from decimal import Decimal
from typing import Any

import pytest
from univo import Finder, Group, InvalidParameterError, MergedRecord, Schema, Text

DAY = datetime.date(2025, 1, 1)
CLIENTS: list[dict[str, Any]] = [
    {"id": 7, "name": "Ada Lovelace", "phone": None, "seen": 2019},
    {"id": 8, "name": "Ada Lovelace", "phone": "555-0100", "seen": 2024, "tags": ["vip"]},
    {"id": 9, "name": "Ada K. Lovelace", "phone": "555-0199", "seen": 2021, "tags": ["vip"]},
    {"id": 10, "name": "Alan Turing", "phone": " "},
]


def finder() -> Finder:
    return Finder(schema=Schema(id_field="id", fields={"name": Text(mode="lexical")}))


def merged(values: list[Any], rule: Any = "most_common", **options: Any) -> MergedRecord:
    records = [{"id": place, "value": value} for place, value in enumerate(values)]
    return finder().merge(records, [range(len(values))], rules={"value": rule}, **options)[0]


def test_each_value_says_which_records_hold_it() -> None:
    before = copy.deepcopy(CLIENTS)
    [result] = finder().merge(CLIENTS, [(7, 8, 9)])
    assert result.members == (7, 8, 9)
    assert result.record == {
        "id": 7,
        "name": "Ada Lovelace",
        "phone": "555-0100",
        "seen": 2019,
        "tags": ["vip"],
    }
    assert result.sources == {"name": (7, 8), "phone": (8,), "seen": (7,), "tags": (8, 9)}
    assert result.discarded == {
        "name": ("Ada K. Lovelace",),
        "phone": ("555-0199",),
        "seen": (2024, 2021),
    }
    assert before == CLIENTS


def test_the_groups_of_a_report_are_merged_in_order() -> None:
    names = ["Acme Corporation", "Globex Industries", "ACME Corporation", "Globex Industrie"]
    records = [{"id": f"r{place}", "name": name} for place, name in enumerate(names)]
    groups = finder().group(records)
    results = finder().merge(records, groups)
    assert [result.members for result in results] == [group.members for group in groups.groups]
    assert [result.record["id"] for result in results] == ["r0", "r1"]
    # Those a person kept, as groups or as IDs.
    assert finder().merge(records, groups.groups[1:]) == results[1:]
    assert finder().merge(records, [["r1", "r3"]]) == results[1:]
    assert finder().merge(records, []) == []


def test_an_iterator_may_fill_the_same_objects_again() -> None:
    def rows() -> Iterator[dict[str, Any]]:
        address: dict[str, list[str]] = {}
        tags: list[str] = []
        row: dict[str, Any] = {"address": address, "tags": tags, "wrapped": (tags,)}
        for place, name in enumerate(["Alice", "Alice", "Bob"]):
            address["city"] = tags[:] = [f"of {name}"]
            row.update(id=place, name=name)
            yield row

    [result] = finder().merge(rows(), [(0, 1)])
    assert result.record == {
        "address": {"city": ["of Alice"]},
        "tags": ["of Alice"],
        "wrapped": (["of Alice"],),
        "id": 0,
        "name": "Alice",
    }
    assert result.sources["name"] == (0, 1)


def test_without_an_id_field_members_are_positions() -> None:
    records: list[dict[str, Any]] = [{"name": "Ada"}, {"name": "Alan"}, {"name": "Ada"}]
    [result] = Finder(fields=["name"]).merge(records, [Group((0, 2), 1.0)])
    assert result.record == {"name": "Ada"}
    assert result.sources == {"name": (0, 2)}


def test_a_nested_id_is_found_and_its_object_kept_whole() -> None:
    records = [{"meta": {"id": n}, "name": name} for n, name in ((1, "Ada"), (2, "Ada L."))]
    schema = Schema(id_field="meta.id", fields={"name": Text(mode="lexical")})
    [result] = Finder(schema=schema).merge(records, [(2, 1)], default="longest")
    assert result.record == {"meta": {"id": 2}, "name": "Ada L."}


@pytest.mark.parametrize(
    ("rule", "values", "kept", "sources"),
    [
        ("most_common", ["a", "b", "b"], "b", (1, 2)),
        ("most_common", ["mxrtxn", "martin", "martxn"], "martxn", (2,)),
        ("most_common", ["b", "a"], "b", (0,)),
        ("most_common", [3, 1, 2], 3, (0,)),
        ("most_common", [1, True, 1.0, True], True, (1, 3)),
        ("most_common", [{"a": [1]}, {"b": 2}, {"b": 2}], {"b": 2}, (1, 2)),
        ("most_common", [None, "", " ", float("nan")], None, ()),
        ("first", [None, "b", "a", "a"], "b", (1,)),
        ("longest", ["ab", "abc", "xyz", "abc"], "abc", (1, 3)),
        ("min", [3, 1, 2, 1], 1, (1, 3)),
        ("max", [datetime.date(2024, 1, 2), DAY, None], DAY, (1,)),
        (sum, [3, 1, None, 2], 6, ()),
        (min, [3, 1, None, 1], 1, (1, 3)),
    ],
)  # fmt: skip
def test_rules(rule: Any, values: list[Any], kept: object, sources: tuple[int, ...]) -> None:
    result = merged(values, rule)
    assert result.record["value"] == kept
    assert type(result.record["value"]) is type(kept)
    assert result.sources["value"] == sources


def test_newest_reads_the_date_of_records_that_have_a_value() -> None:
    records: list[dict[str, Any]] = [
        {"id": 1, "city": "Paris", "seen": 2020},
        {"id": 2, "city": "Lyon", "seen": 2023},
        {"id": 3, "city": None, "seen": 2025},
        {"id": 4, "city": "Nice", "seen": None},
    ]
    options: dict[str, Any] = {"rules": {"city": "newest"}, "newest_by": "seen"}
    [result] = finder().merge(records, [(1, 2, 3, 4)], **options)
    assert result.record["city"] == "Lyon"
    assert result.discarded["city"] == ("Paris", "Nice")
    [undated] = finder().merge(records, [(4,)], **options)
    assert undated.record["city"] == "Nice"


@pytest.mark.parametrize(
    ("groups", "options", "parameter"),
    [
        ([(7, 99)], {}, "groups"),
        ([(7, 8), (8, 9)], {}, "groups"),
        ([()], {}, "groups"),
        (["78"], {}, "groups"),
        ([(7, 8)], {"default": "best"}, "default"),
        ([(7, 8)], {"rules": {"name": "best"}}, "rules"),
        ([(7, 8)], {"rules": {"nmae": "first"}}, "rules"),
        ([(7, 8)], {"rules": {"id": "max"}}, "rules"),
        ([(7, 8)], {"rules": {"name": "newest"}}, "newest_by"),
        ([(7, 8)], {"rules": {"name": "newest"}, "newest_by": "sen"}, "newest_by"),
        ([(7, 8, 9)], {"rules": {"seen": "longest"}}, "rules"),
    ],
)
def test_what_cannot_be_merged_is_refused(
    groups: Any, options: dict[str, Any], parameter: str
) -> None:
    with pytest.raises(InvalidParameterError, match=parameter):
        finder().merge(CLIENTS, groups, **options)


def test_values_that_have_no_order_are_refused() -> None:
    with pytest.raises(InvalidParameterError, match="ordered"):
        merged(["a", 1], "max")


@pytest.mark.parametrize("records", [["Ada", "Alan"], [*CLIENTS, CLIENTS[0]], "Ada"])
def test_records_are_dicts_with_one_id_each(records: Any) -> None:
    with pytest.raises(InvalidParameterError, match="records"):
        finder().merge(records, [(7, 8)])


def test_an_error_does_not_print_an_id() -> None:
    twice = [{"id": "ada@secret.example", "name": "Ada"}] * 2
    others = [{"id": "alan@secret.example", "name": "Alan"}]
    calls: list[tuple[list[dict[str, Any]], Any]] = [
        (twice, []),
        (twice[:1], [["alan@secret.example"]]),
        (others, [["alan@secret.example"], ["alan@secret.example"]]),
        ([{"name": "no ID"}], []),
    ]
    for records, groups in calls:
        with pytest.raises(InvalidParameterError) as raised:
            finder().merge(records, groups)
        assert "secret" not in str(raised.value)


@pytest.mark.parametrize("groups", [None, 3, [7, 8], [[[7]]], {"a": (7, 8)}, Group((7, 8), 1.0)])
def test_what_is_not_groups_is_refused(groups: Any) -> None:
    with pytest.raises(InvalidParameterError, match="groups"):
        finder().merge(CLIENTS, groups)
    with pytest.raises(InvalidParameterError, match="find"):
        finder().merge(CLIENTS, finder().find(CLIENTS))  # type: ignore[arg-type]


def test_no_number_is_a_missing_value_whatever_its_type() -> None:
    assert merged([Decimal("NaN"), Decimal(2), Decimal(1)], "max").record["value"] == 2
    assert merged([Decimal("NaN")]).sources["value"] == ()


def test_arrays_of_pandas_are_compared_as_lists() -> None:
    np = pytest.importorskip("numpy")
    tags = [np.array(["a", "b"]), np.array(["a"]), None, np.array(["a"])]
    result = merged(tags)
    assert result.record["value"].tolist() == ["a"]
    assert result.sources["value"] == (1, 3)
    assert merged([{"in": tag} for tag in tags]).sources["value"] == (1, 3)
    assert merged(tags, "longest").sources["value"] == (0,)
    with pytest.raises(InvalidParameterError, match="ordered"):
        merged(tags, "max")


@pytest.mark.parametrize(
    "wrap",
    [
        lambda value: (value,),
        lambda value: [value],
        lambda value: {"in": value},
        lambda value: {value: "in"},
        lambda value: {value},
        lambda value: frozenset([(value,)]),
    ],
)
def test_types_differ_at_any_depth(wrap: Any) -> None:
    values = [wrap(1), wrap(True), wrap(1.0), wrap(True)]
    assert merged(values).sources["value"] == (1, 3)
    assert merged(values[:2]).sources["value"] == (0,)


def test_arrays_of_different_shapes_are_different() -> None:
    np = pytest.importorskip("numpy")
    pairs = [([1], [[1]]), ([1], [1, 1]), ([], [1]), (np.zeros((0, 2)), np.zeros((0, 3)))]
    for left, right in pairs:
        left, right = np.array(left), np.array(right)
        assert merged([left, right]).sources["value"] == (0,)
        assert merged([left, right, right.copy()]).sources["value"] == (1, 2)
    assert merged([{"in": np.array([1])}, {"in": np.array([[1]])}]).sources["value"] == (0,)


def test_a_field_of_other_records_only_can_have_a_rule() -> None:
    records = [{"id": 1, "name": "Ada"}, {"id": 2, "name": "Ada"}, {"id": 3, "email": "x"}]
    options: dict[str, Any] = {"rules": {"email": "newest"}, "newest_by": "email"}
    assert finder().merge(records, [(1, 2)], **options)[0].record == {"id": 1, "name": "Ada"}


def test_the_object_of_the_id_has_no_rule() -> None:
    schema = Schema(id_field="meta.id", fields={"name": Text(mode="lexical")})
    records = [{"meta": {"id": 1}, "name": "Ada"}]
    for name in ("meta", "meta.id"):
        with pytest.raises(InvalidParameterError, match="rules"):
            Finder(schema=schema).merge(records, [(1,)], rules={name: "max"})


def test_texts_that_are_not_unicode_are_merged() -> None:
    assert merged(["a\ud800", "b", "c"]).sources["value"] == (0,)
