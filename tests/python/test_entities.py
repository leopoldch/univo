"""Finder.resolve: entities proposed from pairs by probability; synthetic records."""

import itertools
import pathlib

import pytest
from univo import (
    Entities,
    Exact,
    Finder,
    InvalidParameterError,
    ResourceLimitError,
    Schema,
    Text,
)

from .test_weights import SCHEMA, people

HOUSE = Schema(
    id_field="id",
    partition_by=["country"],
    fields={
        "name": Text(),
        "born": Text(),
        "city": Text(),
        "email": Exact(),
        "phone": Exact(),
        "sex": Exact(conflict="reject"),
    },
)


def table(persons: int) -> list[dict[str, object]]:
    records, person_of = people(persons)
    for record, person in zip(records, person_of.values(), strict=True):
        number = len(records) + person
        record["country"] = "fr"
        record["email"] = f"{number}@example.org"
        record["phone"] = f"0{number}"
    return records


def ten_and_ten() -> tuple[list[dict[str, object]], tuple[int, ...], tuple[int, ...]]:
    """Two persons of ten records in a table. Their tenth records share a
    phone and have no other field in common: the one pair across them."""
    records = table(200)
    start = len(records)
    ada = {"country": "fr", "name": "ada lovelace", "born": "1815-12-10", "email": "a@x.org"}
    bob = {"country": "fr", "name": "robert boyle", "born": "1627-01-25", "city": "lismore"}
    records += [{"id": start + i, **ada, "city": "london"} for i in range(9)]
    records += [{"id": start + 9 + i, **bob, "email": "b@x.org"} for i in range(9)]
    records.append({"id": start + 18, **ada, "born": None, "phone": "0555"})
    records.append({"id": start + 19, **bob, "name": None, "phone": "0555"})
    first = (*range(start, start + 9), start + 18)
    second = (*range(start + 9, start + 18), start + 19)
    return records, first, second


def test_one_wrong_pair_does_not_join_two_entities_of_ten() -> None:
    records, first, second = ten_and_ten()
    finder = Finder(schema=HOUSE)
    found = finder.find(records, min_probability=0.3, limit=100_000).matches
    pairs = {(match.left_id, match.right_id) for match in found}
    across = pairs & set(itertools.product(first, second))
    assert across == {(first[-1], second[-1])}
    result = finder.resolve(records, min_probability=0.3)
    members = [entity.members for entity in result.entities]
    assert first in members
    assert second in members
    split = {(match.left_id, match.right_id) for match in result.split}
    assert across <= split
    assert "left in different entities" in result.warnings[0]


def test_entities_carry_their_evidence_and_the_pairs_not_followed() -> None:
    records, person_of = people(400)
    finder = Finder(schema=SCHEMA)
    # Entities of two at most: persons of three records leave pairs apart.
    result = finder.resolve(records, min_probability=0.3, max_entity_size=2, limit=100_000)
    found = finder.find(records, min_probability=0.3, limit=100_000)
    probability = {(m.left_id, m.right_id): m.probability for m in found.matches}
    entity_of = {member: number for number, e in enumerate(result.entities) for member in e.members}
    assert len(entity_of) == sum(len(entity.members) for entity in result.entities)
    right = wrong = 0
    for entity in result.entities:
        inside = list(itertools.combinations(entity.members, 2))
        held = [probability[pair] for pair in inside if pair in probability]
        assert entity.completeness == pytest.approx(len(held) / len(inside))
        assert entity.completeness >= 0.3
        assert entity.min_probability == min(p for p in held if p is not None)
        same = sum(person_of[left] == person_of[right_] for left, right_ in inside)
        right, wrong = right + same, wrong + len(inside) - same
    assert right > 100
    assert right > 10 * wrong
    split = [
        match
        for match in found.matches
        if entity_of.get(match.left_id, -1) != entity_of.get(match.right_id, -2)
    ]
    assert split
    assert list(result.split) == split
    assert result.split_pairs == len(split)
    assert result.qualifying_pairs == found.total_matches
    assert result.weights == found.weights
    assert result.processed == len(records)
    assert result.search_profile == "bounded"
    assert not result.candidate_truncated
    # The limit bounds what is returned, not what is counted.
    few = finder.resolve(records, min_probability=0.3, max_entity_size=2, limit=1)
    assert few.split == result.split[:1]
    assert few.entities == result.entities
    assert few.split_pairs == result.split_pairs


def test_entities_do_not_depend_on_the_threads() -> None:
    records, _ = people(500)
    alone, shared = (Finder(schema=SCHEMA, threads=n).resolve(records) for n in (1, 4))
    assert len(records) >= 512
    assert alone == shared


def test_partitions_and_vetoes_hold() -> None:
    records = table(200)
    ada = {"name": "ada lovelace", "born": "1815-12-10", "city": "london", "email": "a@x.org"}
    for number, (country, sex) in enumerate(
        [("fr", "f"), ("fr", "f"), ("fr", None), ("fr", "m"), ("fr", "m"), ("be", "f")]
    ):
        records.append({"id": f"ada-{number}", "country": country, "sex": sex, **ada})
    result = Finder(schema=HOUSE).resolve(records)
    # The record without a sex matches the four others fully, and stays on
    # one side; the record of the other country is alone.
    found = sorted(e.members for e in result.entities if str(e.members[0]).startswith("ada"))
    assert found == [("ada-0", "ada-1", "ada-2"), ("ada-3", "ada-4")]
    exhaustive = Finder(schema=HOUSE).resolve(records, exhaustive=True)
    assert exhaustive.search_profile == "exhaustive"
    assert not any("ada-5" in entity.members for entity in exhaustive.entities)


def test_limits_and_parameters_are_checked() -> None:
    records, _ = people(200)
    finder = Finder(schema=SCHEMA)
    with pytest.raises(ResourceLimitError) as raised:
        finder.resolve(records, max_pairs=3)
    assert raised.value.code == "limit.entity_pairs"
    with pytest.raises(ResourceLimitError) as raised:
        Finder(schema=SCHEMA, max_exhaustive_pairs=3).resolve(records, exhaustive=True)
    assert raised.value.code == "limit.pair_count"
    pairs = finder.resolve(records, max_entity_size=2)
    assert {len(entity.members) for entity in pairs.entities} == {2}
    refused: list[dict[str, object]] = [
        {"min_probability": 0},
        {"min_probability": 1.5},
        {"min_probability": True},
        {"min_completeness": 0.0},
        {"min_completeness": float("nan")},
        {"min_completeness": "0.3"},
        {"max_entity_size": -1},
        {"max_pairs": 1.0},
        {"limit": -1},
        {"max_entries": -1},
    ]
    for option in refused:
        with pytest.raises(InvalidParameterError):
            finder.resolve([], **option)  # type: ignore[arg-type]


def test_nothing_to_resolve() -> None:
    result = Finder(schema=SCHEMA).resolve([])
    assert isinstance(result, Entities)
    assert result.entities == ()
    assert result.split == ()
    assert result.processed == result.qualifying_pairs == result.split_pairs == 0
    assert any("too few" in warning.lower() for warning in result.warnings)


def test_the_stored_index_is_unchanged() -> None:
    finder = Finder(schema=SCHEMA)
    finder.resolve(people(50)[0])
    assert finder.stats()["records"] == 0


def test_the_documented_example_runs() -> None:
    document = pathlib.Path(__file__).resolve().parents[2] / "docs" / "design" / "entities.md"
    text = document.read_text(encoding="utf-8")
    example = text.split("```python\n", 1)[1].split("```", 1)[0]
    exec(compile(example, str(document), "exec"), {})
