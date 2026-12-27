"""Schemas suggested from the values of a table."""

import datetime
import random
import subprocess
import sys

import pytest
import univo
from univo import Exact, Finder, Schema, Text, UnivoError, suggest_schema

Row = dict[str, object]


def persons(count: int = 400) -> list[Row]:
    """Persons, every eighth one a copy of the one before with a typo."""
    draw = random.Random(5)
    rows: list[Row] = []
    for at in range(count):
        first, last = (
            "".join(draw.choice("abcdefghijklmnoprstuvw") for _ in range(7)) for _ in "ab"
        )
        row: Row = {
            "customer_id": at,
            "full_name": f"{first} {last}",
            "first": first,
            "last": last,
            "email": f"{last}{at}@example.org",
            "address": {"city": draw.choice(["Lyon", "Paris"]) + str(draw.randrange(40))},
            "kind": draw.choice(["person", "firm"]),
            "born": draw.randrange(1930, 2005),
            "seen": datetime.date(2020, 1, 1),
            "source": "crm",
            "note": None,
        }
        if at % 8 == 7:
            copied = rows[-1]
            row = {**copied, "customer_id": at, "last": str(copied["last"])[:-1]}
        rows.append(row)
    return rows


def test_each_column_gets_a_use_and_a_reason() -> None:
    suggestion = suggest_schema(persons())
    assert suggestion.schema == Schema(
        id_field="customer_id",
        fields={
            "first": Text(),
            "last": Text(),
            "email": Exact(),
            "address.city": Text(),
            "kind": Exact(),
            "born": Exact(),
        },
    )
    assert set(suggestion.reasons) == set(suggestion.schema.fields)
    assert suggestion.reasons["kind"] == "2 categories"
    assert suggestion.left_out == {
        "full_name": 'repeats "first" and "last"',
        "seen": "field `seen` holds a value of unsupported type `datetime.date`",
        "source": "no other value than one",
        "note": "no value",
    }


def test_the_suggestion_prints_as_the_code_of_its_schema() -> None:
    rows = [{**row, 'a "quoted" name': row["first"]} for row in persons()]
    suggestion = suggest_schema(rows)
    names = {"Schema": Schema, "Text": Text, "Exact": Exact}
    assert eval(str(suggestion), names) == suggestion.schema


def test_a_column_name_cannot_leave_its_comment() -> None:
    rows = [
        {"first\nraise SystemExit": row["first"], "last": row["last"], "all": row["full_name"]}
        for row in persons()
    ]
    suggestion = suggest_schema(rows)
    assert "SystemExit" in suggestion.left_out["all"]
    names = {"Schema": Schema, "Text": Text, "Exact": Exact}
    assert eval(str(suggestion), names) == suggestion.schema


def test_the_suggested_schema_finds_the_copies() -> None:
    rows = persons()
    groups = Finder(schema=suggest_schema(rows).schema).group(rows, min_probability=0.9)
    assert {group.members for group in groups.groups} == {(at - 1, at) for at in range(7, 400, 8)}


def test_a_table_gives_the_suggestion_of_its_rows() -> None:
    pa = pytest.importorskip("pyarrow")
    rows = persons()
    table = pa.Table.from_pylist(rows)
    as_table, as_rows = suggest_schema(table), suggest_schema(iter(rows))
    assert as_table.schema == as_rows.schema
    assert as_table.reasons == as_rows.reasons
    assert as_table.left_out.keys() == as_rows.left_out.keys()
    assert "date" in as_table.left_out["seen"]
    # Two columns of one name are refused, as a Finder refuses them.
    with pytest.raises(UnivoError):
        suggest_schema(pa.table([[1, 2], [3, 4]], names=["a", "a"]))


def test_a_missing_share_is_told() -> None:
    rows = [{"name": f"name {at // 2}", "city": f"city {at // 3}"} for at in range(90)]
    rows[0].pop("city")
    suggestion = suggest_schema(rows)
    assert suggestion.reasons == {"name": "texts", "city": "texts, missing in 2% of the records"}


@pytest.mark.parametrize(
    "records",
    [
        [],
        ["a text", "another"],
        [{"born": datetime.date(1990, 1, 1)}],
        [{1: "one"}],
        {"name": "one record"},
    ],
)
def test_what_has_nothing_to_compare_is_refused(records: object) -> None:
    with pytest.raises(UnivoError):
        suggest_schema(records)  # type: ignore[arg-type]


def test_an_error_does_not_quote_a_value() -> None:
    with pytest.raises(UnivoError) as raised:
        suggest_schema([{"name": float("nan"), "secret": {"secret value"}}])
    assert "secret value" not in str(raised.value)


def test_it_needs_no_model_and_loads_nothing_at_import() -> None:
    code = "import sys, univo; print('univo._api' in sys.modules)"
    ran = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, check=True)
    assert ran.stdout.strip() == "False"
    assert callable(univo.suggest_schema)


def test_the_records_read_can_be_searched_with_the_suggestion() -> None:
    rows: list[Row] = [
        {"name": f"name {at // 2}", "address": {"city": f"city {at // 3}"}} for at in range(30)
    ]
    rows.append({"name": "Zoe", "address": None})
    suggestion = suggest_schema(rows)
    assert "null" in suggestion.left_out["address"]
    Finder(schema=suggestion.schema).find(rows)
