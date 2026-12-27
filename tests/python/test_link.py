"""Pairs across two sources; synthetic records."""

from __future__ import annotations

import random

import pytest
from univo import (
    DuplicateIdError,
    Exact,
    Finder,
    InvalidParameterError,
    InvalidRecordError,
    Report,
    ResourceLimitError,
    Schema,
    Text,
)

from ._arrow import Producer, table, texts
from .test_finder import TINY

WORDS = ["north", "wind", "trader", "acme", "globex", "stark", "wayne", "umbra", "initech"]
SCHEMA = Schema(
    id_field="id",
    partition_by=["land"],
    fields={"name": Text(), "born": Text(), "city": Text(), "kind": Exact(conflict="reject")},
)


def people(count: int, seed: int) -> list[dict[str, object]]:
    """Records of which one in three copies an earlier one, with a typo."""
    rng = random.Random(seed)
    records: list[dict[str, object]] = []
    for _ in range(count):
        if records and rng.random() < 0.35:
            record = dict(rng.choice(records))
            name = str(record["name"])
            at = rng.randrange(len(name))
            record["name"] = name[:at] + "x" + name[at + 1 :]
        else:
            record = {
                "land": rng.choice(["fr", "be"]),
                "name": f"{rng.choice(WORDS)}{rng.randrange(90)} {rng.choice(WORDS)}",
                "born": f"{rng.randrange(1900, 1990)}-{rng.randrange(1, 13):02}-11",
                "city": rng.choice(["lyon", "paris", "lille", None]),
                "kind": rng.choice("ab"),
            }
        records.append(record)
    rng.shuffle(records)
    return records


def numbered(records: list[dict[str, object]], first: int = 0) -> list[dict[str, object]]:
    return [{**record, "id": place} for place, record in enumerate(records, first)]


def found(report: Report) -> dict[tuple[object, object], tuple[float, float | None]]:
    return {(m.left_id, m.right_id): (m.score, m.probability) for m in report.matches}


@pytest.mark.parametrize("threads", [1, 4])
@pytest.mark.parametrize("lefts", [1, 60, 300, 599])
def test_a_link_gives_the_pairs_of_a_report_on_both_across_them(threads: int, lefts: int) -> None:
    records = people(600, seed=lefts)
    left, right = numbered(records[:lefts]), numbered(records[lefts:])
    finder = Finder(schema=SCHEMA, threads=threads)
    linked = finder.link(left, right, min_score=0.7, limit=10**6)
    both = finder.find(left + numbered(records[lefts:], lefts), min_score=0.7, limit=10**6)
    across = {
        (left_id, right_id - lefts): scores
        for (left_id, right_id), scores in found(both).items()
        if isinstance(left_id, int) and isinstance(right_id, int) and left_id < lefts <= right_id
    }
    assert across
    assert found(linked) == across
    assert (linked.total_matches, linked.processed) == (len(across), 600)
    oracle = finder.link(left, right, min_score=0.7, limit=10**6, exhaustive=True)
    assert oracle.matches == linked.matches
    assert finder.stats()["records"] == 0


def test_a_link_by_probability_loses_no_pair() -> None:
    records = people(900, seed=5)
    left, right = numbered(records[:500]), numbered(records[500:])
    finder = Finder(schema=SCHEMA)
    report = finder.link(left, right, min_probability=0.9, limit=10**6)
    oracle = finder.link(left, right, min_probability=0.9, limit=10**6, exhaustive=True)
    assert len(report.matches) > 50
    assert report.weights is not None
    assert (report.matches, report.weights) == (oracle.matches, oracle.weights)


def test_the_same_id_in_both_sources_names_two_records() -> None:
    finder = Finder(id_field="id", fields=["name"])
    left = [{"id": 1, "name": "Acme Corporation"}, {"id": 2, "name": "Acme Corporation"}]
    right = [{"id": 2, "name": "Globex"}, {"id": 1, "name": "acme corporation"}]
    pairs = [(m.left_id, m.right_id, m.kind) for m in finder.link(left, right).matches]
    assert pairs == [(1, 1, "exact"), (2, 1, "exact")]
    with pytest.raises(DuplicateIdError) as caught:
        finder.link(left, [*right, right[0]])
    assert caught.value.record_index == 2
    assert caught.value.__notes__ == ["In the records of right."]
    with pytest.raises(InvalidRecordError) as refused:
        finder.link([{"id": 1, "name": 3.5}], right)
    assert refused.value.__notes__ == ["In the records of left."]


def test_without_ids_each_source_counts_from_zero() -> None:
    report = Finder().link(["Contoso", "Northwind Traders"], ["Northwnd Traders", "contoso"])
    assert {(m.left_id, m.right_id) for m in report.matches} == {(0, 1), (1, 0)}


def test_an_empty_source_gives_no_pair() -> None:
    names = ["Contoso", "Contoso"]
    for left, right in (([], names), (names, []), ([], [])):
        for exhaustive in (False, True):
            assert Finder().link(left, right, exhaustive=exhaustive).total_matches == 0
        assert Finder().link(left, right, min_probability=0.9).total_matches == 0


def test_tables_are_linked_with_each_other_and_with_dicts() -> None:
    names, others = ["Contoso", "Globex"], ["globex", "Initech", "contoso"]
    finder = Finder(fields=["name"])
    rows = [[{"name": name} for name in source] for source in (names, others)]
    expected = finder.link(*rows)
    assert expected.total_matches == 2
    tables = [table(len(source), {"name": texts(source, "u")}) for source in (names, others)]
    assert finder.link(Producer(tables[0]), Producer(tables[1])) == expected
    assert finder.link(rows[0], Producer(tables[1])) == expected
    with pytest.raises(InvalidParameterError) as refused:
        finder.link(rows[0], {"name": "Contoso"})
    assert refused.value.__notes__ == ["In the records of right."]


def test_budgets_count_the_pairs_across_the_sources() -> None:
    names, others = ["online"] * 4, ["online", "cloud", "payments"]
    assert Finder(max_exhaustive_pairs=12).link(names, others, exhaustive=True).candidates == 12
    with pytest.raises(ResourceLimitError):
        Finder(max_exhaustive_pairs=11).link(names, others, exhaustive=True)
    with pytest.raises(ResourceLimitError):
        Finder(max_records=6).link(names, others)
    schema = Schema(fields={"text": Text(mode="semantic")})
    left, right = ([{"text": text} for text in source] for source in (names, others))
    for retrieval in ("exact", "hnsw"):
        finder = Finder(
            schema=schema,
            model_path=TINY,
            offline=True,
            max_semantic_comparisons=11,
            retrieval=retrieval,
        )
        with pytest.raises(ResourceLimitError) as refused:
            finder.link(left, right)
        assert refused.value.code == "limit.semantic_comparisons"
    finder = Finder(schema=schema, model_path=TINY, offline=True, max_semantic_comparisons=12)
    report = finder.link(left, right)
    assert report.matches == finder.link(left, right, exhaustive=True).matches
    assert {(m.left_id, m.right_id) for m in report.matches} >= {(i, 0) for i in range(4)}
