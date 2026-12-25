"""Installed-wheel contracts for pairs decided by learned weights; synthetic records."""

import random
from collections import Counter

import pytest
import univo
from univo import Exact, Finder, IndexCompatibilityError, InvalidParameterError, Schema, Text

SYLLABLES = ["ka", "lo", "mi", "ne", "ra", "to", "vi", "su", "dor", "pel", "ban", "tri", "gon"]
CITIES = ["lyon", "paris", "lille", "nantes", "brest", "nice"]
SCHEMA = Schema(
    id_field="id",
    fields={
        "name": Text(),
        "born": Text(),
        "city": Text(),
        "sex": Exact(conflict="reject"),
    },
)


def people(persons: int) -> tuple[list[dict[str, object]], dict[str | int, int]]:
    """Persons with one to three records each: typos, missing values."""
    rng = random.Random(7)
    records: list[dict[str, object]] = []
    person_of: dict[str | int, int] = {}

    def word(syllables: int) -> str:
        return "".join(rng.choice(SYLLABLES) for _ in range(syllables))

    def typo(text: str) -> str:
        if rng.random() < 0.3:
            at = rng.randrange(len(text))
            return text[:at] + rng.choice("x7e") + text[at + 1 :]
        return text

    for person in range(persons):
        name = f"{word(2)} {word(3)}"
        born = f"{rng.randint(1800, 1950)}-{rng.randint(1, 12):02}-{rng.randint(1, 28):02}"
        city, sex = rng.choice(CITIES), rng.choice("fm")
        for _ in range(rng.randint(1, 3)):
            record: dict[str, object] = {"id": len(records), "name": typo(name), "sex": sex}
            record["born"] = typo(born) if rng.random() < 0.8 else None
            record["city"] = city if rng.random() < 0.75 else None
            person_of[len(records)] = person
            records.append(record)
    return records, person_of


def test_pairs_come_with_a_probability_and_what_each_field_weighs() -> None:
    records, person_of = people(400)
    report = Finder(schema=SCHEMA).find(records, min_probability=0.9, limit=100_000)
    assert report.total_matches == len(report.matches) > 100
    right = sum(person_of[m.left_id] == person_of[m.right_id] for m in report.matches)
    assert right >= 0.95 * len(report.matches)
    previous = float("inf")
    for match in report.matches:
        assert match.probability is not None
        assert 0.9 <= match.probability <= 1.0
        assert match.weight is not None
        assert match.weight <= previous
        previous = match.weight
        assert match.field_weights is not None
        assert list(match.field_weights) == ["name", "born", "city", "sex"]
        evidence = sum(bits for bits in match.field_weights.values() if bits is not None)
        assert evidence == pytest.approx(match.weight)
        # A field without evidence weighs nothing; a veto never comes back.
        for field, similarity in match.field_scores.items():
            assert (similarity is None) == (match.field_weights[field] is None)
        assert "sex" not in match.conflicts
    weights = report.weights
    assert isinstance(weights, univo.Weights)
    assert list(weights.fields) == ["name", "born", "city", "sex"]
    for levels in weights.fields.values():
        assert list(levels) == ["equal", "close", "partial", "different"]
    assert weights.fields["name"]["equal"] > weights.fields["city"]["equal"] > 0
    assert weights.fields["name"]["different"] < 0
    assert weights.prior < 0
    assert not report.warnings


def test_a_lower_minimum_returns_more_and_a_limit_keeps_the_most_certain() -> None:
    records, _ = people(300)
    finder = Finder(schema=SCHEMA)
    sure = finder.find(records, min_probability=0.99, limit=100_000)
    loose = finder.find(records, min_probability=0.2, limit=100_000)
    assert 0 < sure.total_matches < loose.total_matches
    assert {(m.left_id, m.right_id) for m in sure.matches} <= {
        (m.left_id, m.right_id) for m in loose.matches
    }
    few = finder.find(records, min_probability=0.2, limit=5)
    assert [(m.left_id, m.right_id) for m in few.matches] == [
        (m.left_id, m.right_id) for m in loose.matches[:5]
    ]
    assert few.total_matches == loose.total_matches
    assert few.output_truncated
    # The same records, threads or not: the same report.
    alone = Finder(schema=SCHEMA, threads=1).find(records, min_probability=0.2, limit=100_000)
    assert alone.matches == loose.matches
    assert alone.weights == loose.weights


def test_without_a_minimum_probability_nothing_changes() -> None:
    records, _ = people(50)
    report = Finder(schema=SCHEMA).find(records, min_score=0.7)
    assert report.weights is None
    assert report.matches
    for match in report.matches:
        assert match.probability is None
        assert match.weight is None
        assert match.field_weights is None


@pytest.mark.parametrize("value", [0, 0.0, -0.1, 1.5, float("nan"), "0.5", True])
def test_a_minimum_probability_outside_the_unit_interval_is_refused(value: object) -> None:
    with pytest.raises(InvalidParameterError) as error:
        Finder(schema=SCHEMA).find([], min_probability=value)  # type: ignore[arg-type]
    assert error.value.code == "parameter.invalid_option"


def test_too_few_records_give_a_report_and_a_warning() -> None:
    assert Finder(schema=SCHEMA).find([], min_probability=0.5).matches == ()
    report = Finder().find(["Amazon", "Amiazon", "Microsoft"], min_probability=0.5)
    assert report.weights is not None
    assert list(report.weights.fields) == ["<record>"]
    assert any("too few" in warning.lower() for warning in report.warnings)


def test_weights_learned_once_decide_one_record_at_a_time() -> None:
    records, person_of = people(400)
    finder = Finder(schema=SCHEMA)
    finder.add(records)
    assert finder.stats()["fitted"] == 0
    weights = finder.fit()
    stats = finder.stats()
    assert (stats["fitted"], stats["fitted_records"], stats["fitted_generation"]) == (
        1,
        len(records),
        1,
    )
    # A fit changes no record: the generation is that of the last change.
    assert stats["generation"] == 1
    # The weights kept are those a report over the same records learns, and
    # each pair of that report comes back from both of its records with the
    # same probability, the same weight and the same bits in each field.
    report = Finder(schema=SCHEMA).find(records, min_probability=0.9, limit=100_000)
    assert weights == report.weights
    pairs = {(match.left_id, match.right_id): match for match in report.matches}
    seen = 0
    for record in records:
        found = finder.search(record, min_probability=0.9, limit=1000)
        assert found.weights == weights
        assert found.total_matches == len(found.matches)
        assert not found.warnings
        previous = float("inf")
        for match in found.matches:
            assert match.left_id == record["id"]
            assert isinstance(match.right_id, int)
            pair = (min(match.left_id, match.right_id), max(match.left_id, match.right_id))
            expected = pairs[pair]
            assert match.probability == expected.probability
            assert match.weight == expected.weight
            assert match.field_weights == expected.field_weights
            assert match.score == expected.score
            assert match.weight is not None
            assert match.weight <= previous
            previous = match.weight
            seen += 1
    assert seen == 2 * len(pairs) > 200
    right = sum(person_of[left] == person_of[right] for left, right in pairs)
    assert right >= 0.95 * len(pairs)
    # By score, nothing changes.
    by_score = finder.search(records[0], min_score=0.7)
    assert by_score.weights is None
    assert all(match.probability is None for match in by_score.matches)


def test_a_record_that_is_not_stored_is_weighed_as_if_it_were() -> None:
    records, _ = people(300)
    finder = Finder(schema=SCHEMA)
    finder.add(records)
    finder.fit()
    compared = 0
    for record in records[::17]:
        stored = finder.search(record, min_probability=0.2, limit=1000)
        assert finder.remove([record["id"]]) == []  # type: ignore[list-item]
        absent = finder.search(record, min_probability=0.2, limit=1000)
        assert finder.add([record]) == [record["id"]]
        assert [(m.right_id, m.probability, m.field_weights) for m in absent.matches] == [
            (m.right_id, m.probability, m.field_weights) for m in stored.matches
        ]
        compared += len(stored.matches)
    assert compared > 10


def test_a_probability_is_refused_before_a_fit() -> None:
    records, _ = people(30)
    finder = Finder(schema=SCHEMA)
    finder.add(records[:-1])
    for by_probability in (
        lambda: finder.search(records[-1], min_probability=0.9),
        lambda: finder.check_or_add(records[-1], min_probability=0.9),
    ):
        with pytest.raises(IndexCompatibilityError) as error:
            by_probability()
        assert error.value.code == "state.not_fitted"
    assert finder.stats()["records"] == len(records) - 1
    # A decision by score needs no weights.
    assert finder.check_or_add(records[-1], min_score=0.99).status == "inserted"


@pytest.mark.parametrize("value", [0, 0.0, -0.1, 1.5, float("nan"), "0.5", True])
def test_search_and_check_or_add_refuse_a_minimum_outside_the_unit_interval(
    value: object,
) -> None:
    finder = Finder(schema=SCHEMA)
    finder.add(people(5)[0])
    finder.fit()
    record = {"id": "new", "name": "kalo mine"}
    with pytest.raises(InvalidParameterError) as error:
        finder.search(record, min_probability=value)  # type: ignore[arg-type]
    assert error.value.code == "parameter.invalid_option"
    with pytest.raises(InvalidParameterError) as error:
        finder.check_or_add(record, min_probability=value)  # type: ignore[arg-type]
    assert error.value.code == "parameter.invalid_option"
    assert finder.stats()["records"] == len(people(5)[0])


def test_check_or_add_decides_by_probability_without_learning_again() -> None:
    records, person_of = people(400)
    first = [record for position, record in enumerate(records) if position % 4 != 3]
    finder = Finder(schema=SCHEMA)
    finder.add(first)
    weights = finder.fit()
    statuses: Counter[str] = Counter()
    stored = {record["id"] for record in first}
    for record in records[3::4]:
        expected = finder.search(record, min_probability=0.9)
        decision = finder.check_or_add(record, min_probability=0.9)
        statuses[decision.status] += 1
        assert decision.report.weights == weights
        assert decision.report.matches == expected.matches
        if decision.status == "inserted":
            assert decision.id == record["id"]
            assert decision.report.matches == ()
            stored.add(record["id"])
        else:
            assert decision.id is None
            if decision.status == "review":
                assert decision.report.matches
            for match in decision.report.matches:
                assert match.probability is not None
                assert match.probability >= 0.9
                assert match.right_id in stored
    assert statuses["inserted"] > 20
    assert statuses["review"] > 20
    stats = finder.stats()
    assert stats["records"] == len(stored) == len(first) + statuses["inserted"]
    assert stats["fitted_records"] == len(first)
    assert stats["generation"] == 1 + statuses["inserted"]
    # Most of what was kept out is a record of a person already stored.
    kept_out = [record for record in records[3::4] if record["id"] not in stored]
    persons = {person_of[identifier] for identifier in stored}  # type: ignore[index]
    known = sum(person_of[record["id"]] in persons for record in kept_out)  # type: ignore[index]
    assert known >= 0.95 * len(kept_out)


def test_weights_stay_as_learned_and_reports_say_when_the_index_outgrew_them() -> None:
    records, _ = people(300)
    third = len(records) // 3
    finder = Finder(schema=SCHEMA)
    finder.add(records[:third])
    weights = finder.fit()
    assert not finder.search(records[0], min_probability=0.5).warnings
    # Twice as many records: the weights are still read as learned.
    finder.add(records[third : 2 * third])
    assert not finder.search(records[0], min_probability=0.5).warnings
    finder.upsert(records[: 2 * third])
    finder.remove([records[1]["id"]])  # type: ignore[list-item]
    report = finder.search(records[0], min_probability=0.5)
    assert report.weights == weights
    assert not report.warnings
    # More than twice as many: still the same weights, and a warning.
    finder.add(records[2 * third :])
    report = finder.search(records[0], min_probability=0.5)
    assert report.weights == weights
    assert [warning for warning in report.warnings if "fit again" in warning]
    decision = finder.check_or_add({"id": "new", "name": "kalo mine"}, min_probability=0.5)
    assert [warning for warning in decision.report.warnings if "fit again" in warning]
    stats = finder.stats()
    assert stats["fitted_records"] == third
    assert stats["records"] > 2 * third
    # Only a fit learns again.
    assert finder.fit() != weights
    assert not finder.search(records[0], min_probability=0.5).warnings
    assert finder.stats()["fitted_records"] == finder.stats()["records"]
    assert finder.stats()["fitted_generation"] == finder.stats()["generation"]


def test_too_few_records_to_fit_give_weights_and_a_warning() -> None:
    finder = Finder()
    assert list(finder.fit().fields) == ["<record>"]
    assert finder.stats()["fitted"] == 1
    finder.add(["Amazon", "Amiazon", "Microsoft"])
    finder.fit()
    report = finder.search("Amazon", min_probability=0.5)
    assert any("too few" in warning.lower() for warning in report.warnings)
