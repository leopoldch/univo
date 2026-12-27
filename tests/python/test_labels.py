"""Installed-wheel contracts for labelled pairs: what to ask, and what answers change."""

import json
from collections.abc import Callable

import pytest
from univo import Finder, InvalidParameterError, Report, Schema

from .test_weights import SCHEMA, people

Label = tuple[str | int, str | int, bool]


def answered(report: Report, person_of: dict[str | int, int]) -> list[Label]:
    return [
        (m.left_id, m.right_id, person_of[m.left_id] == person_of[m.right_id])
        for m in report.matches
    ]


def test_suggested_pairs_are_uncertain_new_and_never_vetoed() -> None:
    records, person_of = people(400)
    finder = Finder(schema=SCHEMA)
    labels: list[Label] = []
    for _ in range(3):
        report = finder.suggest(records, limit=10, labels=labels)
        assert len(report.matches) == report.total_matches == 10
        assert not report.warnings
        for match in report.matches:
            assert match.probability is not None
            assert "sex" not in match.conflicts
        assert any(0.05 < (m.probability or 0) < 0.95 for m in report.matches)
        labels += answered(report, person_of)
    assert len({frozenset(label[:2]) for label in labels}) == 30
    assert finder.stats()["records"] == 0


def test_labels_change_the_weights_of_find_and_group_alike() -> None:
    records, person_of = people(400)
    finder = Finder(schema=SCHEMA)
    labels = answered(finder.suggest(records, limit=40), person_of)
    plain = finder.find(records, min_probability=0.5, limit=100_000)
    report = finder.find(records, min_probability=0.5, limit=100_000, labels=iter(labels))
    assert report.weights is not None
    assert report.weights != plain.weights
    assert finder.group(records, min_probability=0.5, labels=labels).weights == report.weights
    assert finder.find(records, min_probability=0.5, limit=100_000, labels=[]) == plain
    alone = Finder(schema=SCHEMA, threads=1)
    assert alone.find(records, min_probability=0.5, limit=100_000, labels=labels) == report
    for match in report.matches:
        assert match.field_weights is not None
        evidence = sum(bits for bits in match.field_weights.values() if bits is not None)
        assert evidence == pytest.approx(match.weight)


def test_answers_move_the_matches_their_way() -> None:
    records, _ = people(400)
    finder = Finder(schema=SCHEMA)

    def matches(labels: list[Label]) -> int:
        report = finder.find(records, min_probability=0.5, limit=1, labels=labels)
        return report.total_matches

    asked = [(m.left_id, m.right_id) for m in finder.suggest(records, limit=30).matches]
    refused = matches([(*pair, False) for pair in asked])
    accepted = matches([(*pair, True) for pair in asked])
    assert refused < matches([]) < accepted


def test_two_sources_are_asked_about_and_labelled_by_side() -> None:
    records, person_of = people(400)
    half = len(records) // 2
    # The same IDs on both sides name two records.
    left = records[:half]
    right = [{**record, "id": position} for position, record in enumerate(records[half:])]
    finder = Finder(schema=SCHEMA)
    asked = finder.suggest(left, right, limit=20)
    assert len(asked.matches) == 20
    labels = [
        (m.left_id, m.right_id, person_of[m.left_id] == person_of[int(m.right_id) + half])
        for m in asked.matches
    ]
    again = finder.suggest(left, right, limit=20, labels=labels)
    pairs = {(m.left_id, m.right_id) for m in again.matches}
    assert not pairs & {label[:2] for label in labels}
    report = finder.link(left, right, min_probability=0.5, labels=labels)
    assert not report.warnings
    assert report.weights != finder.link(left, right, min_probability=0.5).weights


def test_records_without_ids_are_labelled_by_position() -> None:
    records, person_of = people(300)
    rows = [{key: value for key, value in row.items() if key != "id"} for row in records]
    finder = Finder(schema=Schema(fields=SCHEMA.fields))
    labels = answered(finder.suggest(rows), person_of)
    with_ids = Finder(schema=SCHEMA).find(records, min_probability=0.5, labels=labels)
    without = finder.find(rows, min_probability=0.5, labels=labels)
    assert without.weights == with_ids.weights
    assert not without.warnings


def test_labels_left_out_are_told() -> None:
    records, _ = people(300)
    finder = Finder(schema=SCHEMA)
    labels: list[Label] = [(0, 10**9, True), ("0", 1, False)]
    calls: list[Callable[[], tuple[str, ...]]] = [
        lambda: finder.find(records, min_probability=0.5, labels=labels).warnings,
        lambda: finder.group(records, min_probability=0.5, labels=labels).warnings,
        lambda: finder.suggest(records, labels=labels).warnings,
    ]
    for call in calls:
        assert any("Labels not used: 2." in warning for warning in call())


@pytest.mark.parametrize(
    "labels",
    [
        None,
        "yes",
        {1: 2},
        [1],
        [(1, 2)],
        [(1, 2, "yes")],
        [(1, 2, 1)],
        [(1, 1, True)],
    ],
)
def test_labels_of_another_shape_are_refused(labels: object) -> None:
    records, _ = people(20)
    with pytest.raises(InvalidParameterError) as error:
        Finder(schema=SCHEMA).find(records, min_probability=0.5, labels=labels)  # type: ignore[arg-type]
    assert error.value.code == "parameter.invalid_option"


def test_labels_need_a_minimum_probability_and_agree() -> None:
    records, person_of = people(200)
    finder = Finder(schema=SCHEMA)
    ((left, right, same),) = answered(finder.suggest(records, limit=1), person_of)
    for call in (finder.find, finder.group):
        with pytest.raises(InvalidParameterError, match="min_probability"):
            call(records, labels=[(left, right, same)])
    with pytest.raises(InvalidParameterError, match="positions 0 and 1 contradict"):
        finder.suggest(records, labels=[(left, right, same), (right, left, not same)])
    with pytest.raises(InvalidParameterError, match=r"IDs.* position 1 is not"):
        finder.suggest(records, labels=[(1, 2, True), (1.5, 2, True)])  # type: ignore[list-item]
    with pytest.raises(InvalidParameterError, match="True or False: the one at position 1"):
        finder.suggest(records, labels=[(1, 2, True), (1, 3, 1)])  # type: ignore[list-item]


def test_labels_read_back_from_json_are_the_same() -> None:
    records, person_of = people(300)
    finder = Finder(schema=SCHEMA)
    labels = answered(finder.suggest(records), person_of)
    stored = json.loads(json.dumps(labels))
    assert isinstance(stored[0], list)
    report = finder.find(records, min_probability=0.5, labels=stored)
    assert report == finder.find(records, min_probability=0.5, labels=labels)


def test_labels_that_mislead_are_told() -> None:
    records, person_of = people(300)
    finder = Finder(schema=SCHEMA)
    twins: list[Label] = [
        (left, right, True)
        for left in range(len(records))
        for right in range(left + 1, len(records))
        if person_of[left] == person_of[right]
    ]
    assert len(twins) >= 10

    def warnings(labels: list[Label]) -> str:
        return " ".join(finder.find(records, min_probability=0.5, labels=labels).warnings)

    assert "All 10 labels say one entity" in warnings(twins[:10])
    assert "say one entity" not in warnings(twins[:9])
    assert "look like two" not in warnings(twins)
    # Positions kept from a table that has changed since.
    rows = [{key: value for key, value in row.items() if key != "id"} for row in records]
    moved = Finder(schema=Schema(fields=SCHEMA.fields)).find(
        [rows[-1], *rows], min_probability=0.5, labels=twins
    )
    assert any("look like two" in warning for warning in moved.warnings)


def test_nothing_to_ask_gives_an_empty_report() -> None:
    finder = Finder(schema=SCHEMA)
    assert finder.suggest([]).matches == ()
    assert finder.suggest(people(50)[0], limit=0).matches == ()
