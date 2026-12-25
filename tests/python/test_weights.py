"""Installed-wheel contracts for pairs decided by learned weights; synthetic records."""

import random

import pytest
import univo
from univo import Exact, Finder, InvalidParameterError, Schema, Text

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


def people(persons: int, seed: int = 7) -> tuple[list[dict[str, object]], dict[str | int, int]]:
    """Persons with one to three records each: typos, missing values."""
    rng = random.Random(seed)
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


def tenants() -> tuple[list[dict[str, object]], Schema]:
    """A large tenant with persons of six cities, and a small one of a single city."""
    large, _ = people(400)
    small, _ = people(60, seed=11)
    records: list[dict[str, object]] = [dict(record, tenant="large") for record in large]
    for record in small:
        city = None if record["city"] is None else "metz"
        records.append(dict(record, id=len(records), city=city, tenant="small"))
    schema = Schema(id_field="id", partition_by=("tenant",), fields=dict(SCHEMA.fields))
    return records, schema


def test_a_value_weighs_by_how_common_it_is_in_its_partition() -> None:
    records, schema = tenants()
    tenant = {record["id"]: record["tenant"] for record in records}
    city = {record["id"]: record["city"] for record in records}
    report = Finder(schema=schema).find(records, min_probability=0.5, limit=100_000)
    bits: dict[str, list[float]] = {"large": [], "small": []}
    for match in report.matches:
        assert tenant[match.left_id] == tenant[match.right_id]
        assert match.field_weights is not None
        weight = match.field_weights["city"]
        if weight is not None and city[match.left_id] == city[match.right_id]:
            bits[str(tenant[match.left_id])].append(weight)
    assert len(bits["large"]) > 100
    assert len(bits["small"]) > 10
    # One record in six is of each city of the large tenant: sharing one says
    # something. Every record of the small tenant is of metz, which one record
    # in eight holds over the two tenants: there, sharing it says next to
    # nothing, whatever it would say elsewhere.
    assert min(bits["large"]) > 1.5
    assert max(bits["small"]) < 1.0


def test_one_partition_weighs_as_no_partition() -> None:
    records, _ = people(300)
    plain = Finder(schema=SCHEMA).find(records, min_probability=0.2, limit=100_000)
    schema = Schema(id_field="id", partition_by=("tenant",), fields=dict(SCHEMA.fields))
    one = Finder(schema=schema).find(
        [dict(record, tenant="all") for record in records], min_probability=0.2, limit=100_000
    )
    assert plain.total_matches == one.total_matches > 100
    assert plain.weights == one.weights
    for left, right in zip(plain.matches, one.matches, strict=True):
        assert (left.left_id, left.right_id) == (right.left_id, right.right_id)
        # The same bits, to the last one.
        assert (left.weight, left.probability) == (right.weight, right.probability)
        assert left.field_weights == right.field_weights
