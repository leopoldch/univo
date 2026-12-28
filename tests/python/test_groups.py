"""Finder.group: exact and conservative groups, never a transitive closure."""

import pathlib
import random

import pytest
from univo import Exact, Finder, InvalidParameterError, ResourceLimitError, Schema, Text


def finder() -> Finder:
    return Finder(
        schema=Schema(
            fields={"name": Text(), "kind": Exact(conflict="reject")},
            id_field="id",
            partition_by=["tenant"],
        )
    )


def records(*rows: tuple[str, str, str]) -> list[dict[str, object]]:
    return [
        {"id": index, "tenant": tenant, "name": name, "kind": kind}
        for index, (tenant, name, kind) in enumerate(rows)
    ]


def test_exact_and_conservative_groups() -> None:
    groups = finder().group(
        records(
            ("t1", "Acme", "a"),
            ("t1", "ACME", "a"),
            ("t2", "Acme", "a"),
            ("t1", "acme", "a"),
            ("t1", "Globex", "a"),
        )
    )
    assert groups.exact == ((0, 1, 3),)
    assert [(group.members, group.min_score) for group in groups.groups] == [((0, 1, 3), 1.0)]
    assert groups.processed == 5
    assert groups.search_profile == "bounded"
    assert groups.warnings == ()


def test_a_chain_stays_open_and_is_reported() -> None:
    groups = finder().group(
        records(("t1", "abcdefgh", "a"), ("t1", "abcdefgx", "a"), ("t1", "abcdefxx", "a")),
        min_score=0.9,
    )
    assert [group.members for group in groups.groups] == [(0, 1)]
    assert (groups.qualifying_pairs, groups.split_pairs) == (2, 1)
    assert "not transitive" in groups.warnings[0]


def test_size_limit_vetoes_and_exhaustive_agreement() -> None:
    rows = records(
        ("t1", "Acme Corporation", "a"),
        ("t1", "Acme Corporatio", "a"),
        ("t1", "Acme Corporaton", "a"),
        ("t1", "Acme Corporation", "b"),
    )
    whole = finder().group(rows)
    assert [group.members for group in whole.groups] == [(0, 1, 2)]
    limited = finder().group(rows, max_group_size=2)
    assert all(len(group.members) == 2 for group in limited.groups)
    exhaustive = finder().group(rows, exhaustive=True)
    assert exhaustive.groups == whole.groups
    assert exhaustive.search_profile == "exhaustive"


def test_records_without_ids_are_named_by_position() -> None:
    groups = Finder().group(["Acme", "Globex", "ACME"])
    assert groups.exact == ((0, 2),)


def test_limits_and_parameters_are_checked() -> None:
    rows = records(*(("t1", f"Acme Corporation {i % 2}", "a") for i in range(6)))
    with pytest.raises(ResourceLimitError) as raised:
        finder().group(rows, max_pairs=0, min_score=0.5)
    assert raised.value.code == "limit.group_pairs"
    with pytest.raises(InvalidParameterError):
        finder().group(rows, min_score=1.5)
    with pytest.raises(InvalidParameterError):
        finder().group(rows, max_group_size=-1)


def test_the_documented_example_runs() -> None:
    document = pathlib.Path(__file__).resolve().parents[2] / "docs" / "design" / "groups.md"
    text = document.read_text(encoding="utf-8")
    example = text.split("```python\n", 1)[1].split("```", 1)[0]
    exec(compile(example, str(document), "exec"), {})


def persons() -> tuple[list[dict[str, object]], dict[int, int]]:
    """Persons of three records: all fields, then no email, then hardly more than the email."""
    rng = random.Random(4)
    word = "".join
    letters = "abcdefghijklmnopqrstuvwxyz"
    firsts = [word(rng.choices(letters, k=6)) for _ in range(20)]
    lasts = [word(rng.choices(letters, k=8)) for _ in range(60)]
    rows: list[dict[str, object]] = []
    person: dict[int, int] = {}
    for number in range(200):
        first, last = rng.choice(firsts), rng.choice(lasts)
        born = f"{rng.randint(1900, 1999)}-{rng.randint(1, 12):02}-{rng.randint(1, 28):02}"
        email = f"{word(rng.choices(letters, k=8))}@example.org"
        for values in (
            (first, last, born, email),
            (first, last, born, None),
            (first, None, None, email),
        ):
            person[len(rows)] = number
            names = ("first", "last", "born", "email")
            rows.append({"id": len(rows), **dict(zip(names, values, strict=True))})
    return rows, person


PERSON = {"first": Text(), "last": Text(), "born": Text(), "email": Text()}


def test_entities_hold_records_that_only_a_third_one_links() -> None:
    rows, person = persons()
    schema = Schema(fields=PERSON, id_field="id")
    found = Finder(schema=schema).group(rows, min_probability=0.9)
    members = [group.members for group in found.groups]
    # The second and the third record of a person share only a first name.
    pairs = Finder(schema=schema).find(rows, min_probability=0.9, limit=10_000).matches
    assert not any({pair.left_id % 3, pair.right_id % 3} == {1, 2} for pair in pairs)
    whole = [group for group in members if len(group) == 3]
    assert len(whole) > 180
    assert all(len({person[int(record)] for record in group}) == 1 for group in whole)
    assert all(0.2 <= (group.probability or 0) <= 1 for group in found.groups)
    assert found.weights is not None
    assert set(found.weights.fields) == set(PERSON)
    by_score = Finder(schema=schema).group(rows)
    assert by_score.weights is None
    assert all(group.probability is None for group in by_score.groups)


def test_entities_respect_vetoes_and_say_what_they_learned_from() -> None:
    rows, _ = persons()
    for row in rows:
        row["kind"] = "b" if int(str(row["id"])) % 3 == 1 else "a"
    schema = Schema(
        fields={**PERSON, "kind": Exact(conflict="reject")},
        id_field="id",
    )
    found = Finder(schema=schema).group(rows, min_probability=0.9)
    assert found.groups
    assert all(int(record) % 3 != 1 for group in found.groups for record in group.members)
    few = Finder(schema=schema).group(rows[:6], min_probability=0.9)
    assert any("Too few candidate pairs" in warning for warning in few.warnings)


@pytest.mark.parametrize("wrong", [0, 1.5, "0.9", True])
def test_the_minimum_probability_of_groups_is_checked(wrong: object) -> None:
    with pytest.raises(InvalidParameterError):
        finder().group(records(("t1", "Acme", "a")), min_probability=wrong)  # type: ignore[arg-type]


def customers(count: int, cities: int) -> tuple[list[dict[str, object]], list[int]]:
    """Customers with a nearly unique phone and one of few cities; three in ten are copied."""
    rng = random.Random(1)
    parts = [a + b for a in "bdklmnrstv" for b in "aeio"]
    names = [
        ["".join(rng.choices(parts, k=rng.randint(2, 4))) for _ in range(n)] for n in (200, 2000)
    ]
    places = ["".join(rng.choices(parts, k=3)) for _ in range(cities)]
    rows: list[dict[str, object]] = []
    people: list[int] = []
    for number in range(count):
        name = " ".join(rng.choice(known) for known in names)
        phone = f"06{rng.randrange(10**8):08}"
        city = rng.choice(places)
        rows.append({"name": name, "phone": phone, "city": city})
        people.append(number)
        if rng.random() < 0.3:
            at = rng.randrange(1, len(name) - 1)
            typo = name[:at] + name[at + 1 :] if rng.random() < 0.6 else name
            rows.append(
                {"name": typo, "phone": None if rng.random() < 0.4 else phone, "city": city}
            )
            people.append(number)
    return rows, people


def test_one_of_few_cities_is_not_learned_as_one_person() -> None:
    rows, people = customers(8_000, 3)
    finder = Finder(fields=["name", "phone", "city"])
    report = finder.find(rows, min_probability=0.9, limit=100_000)
    right = sum(people[int(m.left_id)] == people[int(m.right_id)] for m in report.matches)
    true = len(rows) - 8_000
    assert right > 0.6 * true
    assert right > 0.9 * report.total_matches
    assert not report.warnings
    assert finder.group(rows, min_probability=0.9).groups


def test_the_groups_left_apart_are_explained_by_their_rule() -> None:
    rows, _ = persons()
    finder = Finder(schema=Schema(fields=PERSON, id_field="id"))
    (learned,) = finder.group(rows, min_probability=0.9, max_group_size=0).warnings
    assert "too unlikely" in learned
    assert "transitive" not in learned
