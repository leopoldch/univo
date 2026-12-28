"""Installed-wheel contracts for Finder; all records and models are synthetic."""

import copy
import datetime
import pathlib
import random
from collections.abc import Iterator
from concurrent.futures import ThreadPoolExecutor

import pytest
from univo import (
    DuplicateIdError,
    Exact,
    Finder,
    InvalidParameterError,
    InvalidRecordError,
    InvalidSchemaError,
    ModelUnavailableError,
    ResourceLimitError,
    Schema,
    Text,
    _univo,
)

TINY = pathlib.Path(__file__).resolve().parents[1] / "fixtures" / "models" / "tiny"


def test_quickstart_and_temporary_index() -> None:
    finder = Finder(offline=True)
    report = finder.find(["Amazon", "Amiazon", "Microsoft"])
    assert [(m.left_id, m.right_id) for m in report.matches] == [(0, 1)]
    assert report.matches[0].kind == "candidate"
    assert not finder.config()["model_loaded"]
    assert finder.stats()["records"] == 0
    assert finder.add(["Amazon"]) == [0]
    assert finder.add(["Microsoft"]) == [1]
    finder.find(["Other", "other"])
    assert finder.stats()["records"] == 2
    assert finder.search("Amazon").matches[0].right_id == 0


def test_partitions_vetoes_ids_and_input_preservation() -> None:
    schema = Schema(
        id_field="id",
        partition_by=["tenant"],
        fields={
            "name": Text(),
            "env": Exact(conflict="reject"),
        },
    )
    records = [
        {"id": "a", "tenant": "x", "name": "Amazon", "env": "prod"},
        {"id": "b", "tenant": "x", "name": "AMAZON", "env": "prod"},
        {"id": "c", "tenant": "y", "name": "Amazon", "env": "prod"},
        {"id": "d", "tenant": "x", "name": "Amazon", "env": "test"},
    ]
    original = copy.deepcopy(records)
    finder = Finder(schema=schema, offline=True)
    assert finder.add(records) == ["a", "b", "c", "d"]
    report = finder.find(records)
    assert [(m.left_id, m.right_id) for m in report.matches] == [("a", "b")]
    assert report.matches[0].kind == "exact"
    assert any("case" in reason for reason in report.matches[0].reasons)
    assert [m.right_id for m in finder.search(records[0]).matches] == ["b"]
    assert finder.stats()["generation"] == report.generation == 1
    assert records == original


def test_add_is_atomic_and_errors_carry_batch_location() -> None:
    finder = Finder(fields=["name"], id_field="id")
    finder.add([{"id": 1, "name": "Amazon"}])
    before = finder.stats()
    with pytest.raises(InvalidRecordError) as failure:
        finder.add([{"id": 2, "name": "Amazon"}, {"id": 3, "name": object()}])
    assert failure.value.code == "record.unsupported_type"
    assert failure.value.path == "name"
    assert failure.value.record_index == 1
    assert finder.stats() == before
    with pytest.raises(DuplicateIdError):
        finder.add([{"id": 2, "name": "Amazon"}, {"id": 1, "name": "Amazon"}])
    assert finder.stats() == before
    assert finder.add([{"id": "1", "name": "Amazon"}]) == ["1"]


def test_only_selected_values_are_converted() -> None:
    finder = Finder(fields=["nested.name"])
    row = {"nested": {"name": "Amazon", "ignored": object()}, "ignored": object()}
    assert finder.add([row]) == [0]
    assert finder.search(row).matches[0].kind == "exact"


@pytest.mark.parametrize(
    ("value", "code"),
    [
        (float("nan"), "record.non_finite_number"),
        (2**100, "record.integer_out_of_range"),
        (object(), "record.unsupported_type"),
    ],
)
def test_selected_typed_values_fail(value: object, code: str) -> None:
    finder = Finder(schema=Schema(fields={"v": Exact()}))
    with pytest.raises(InvalidRecordError) as failure:
        finder.add([{"v": value}])
    assert failure.value.code == code
    assert finder.stats()["records"] == 0


def test_typed_exact_and_missing_evidence() -> None:
    finder = Finder(schema=Schema(fields={"v": Exact()}))
    report = finder.find([{"v": True}, {"v": 1}, {"v": "1"}, {}, {}])
    assert report.matches == ()
    assert finder.find([{}, {}], exhaustive=True).matches == ()


def test_output_limit_and_oracle_agree() -> None:
    finder = Finder()
    records = ["Amazon", "Amazon", "Amazon", "Amiazon", "Microsoft"]
    union = finder.find(records, limit=2)
    oracle = finder.find(records, limit=2, exhaustive=True)
    assert union.matches == oracle.matches
    assert union.total_matches == oracle.total_matches == 6
    assert union.output_truncated
    assert not union.candidate_truncated
    assert union.search_profile == "bounded"
    assert oracle.search_profile == "exhaustive"
    assert oracle.candidates == len(records) * (len(records) - 1) // 2
    assert finder.find(records, limit=0).matches == ()
    assert finder.find(records, limit=0).total_matches == 6


def test_candidate_work_limit_is_observable() -> None:
    finder = Finder()
    finder.add(["Amazon", "Amazon", "Amiazon"])
    report = finder.search("Amazon", max_entries=0)
    assert report.candidate_truncated
    assert not report.output_truncated
    assert len(report.matches) == 2  # Exact lane is never work-limited.
    assert report.warnings


def test_resource_limits_and_cycles_are_bounded() -> None:
    finder = Finder(schema=Schema(fields={"v": Exact()}, max_depth=3), max_records=2)
    cycle: list[object] = []
    cycle.append(cycle)
    with pytest.raises(ResourceLimitError) as failure:
        finder.add([{"v": cycle}])
    assert failure.value.code == "limit.nesting_depth"
    assert finder.stats()["records"] == 0
    with pytest.raises(ResourceLimitError):
        finder.add({"v": n} for n in range(3))
    assert finder.stats()["records"] == 0
    small = Finder(schema=Schema(fields={"v": Exact()}, max_selected_bytes=64))
    with pytest.raises(ResourceLimitError):
        small.add([{"v": "x" * 65}])


def test_schema_and_options_fail_early() -> None:
    with pytest.raises(InvalidSchemaError):
        Schema(fields={})
    with pytest.raises(InvalidSchemaError):
        Schema(fields={"name": Text(weight=0)})
    with pytest.raises(InvalidParameterError):
        Finder(threads=0)
    with pytest.raises(InvalidParameterError):
        Finder(model="default", model_path=TINY)
    with pytest.raises(InvalidParameterError):
        Schema(fields={"name": Text(mode="bad")})  # type: ignore[arg-type]
    for minimum in (0.0, float("nan"), 2.0):
        with pytest.raises(InvalidParameterError):
            Finder().find([], min_score=minimum)
    with pytest.raises(InvalidParameterError):
        Finder().search("Amazon", limit=-1)


def test_lazy_local_model_and_thread_budget() -> None:
    finder = Finder(
        schema=Schema(fields={"text": Text(mode="semantic")}),
        model_path=TINY,
        offline=True,
        threads=2,
    )
    assert not finder.config()["model_loaded"]
    assert finder.add([{"text": "online retail"}, {"text": "online retail"}]) == [0, 1]
    assert finder.config()["model_loaded"]
    assert finder.config()["threads"] == 2
    assert finder.search({"text": "online retail"}).matches[0].score == pytest.approx(1)


def test_offline_model_failure_leaves_no_records(tmp_path: pathlib.Path) -> None:
    finder = Finder(
        schema=Schema(fields={"text": Text(mode="semantic")}), offline=True, cache_dir=tmp_path
    )
    with pytest.raises(ModelUnavailableError):
        finder.add([{"text": "hello"}])
    assert finder.stats()["records"] == 0


def test_concurrent_batches_are_serialized() -> None:
    finder = Finder(fields=["name"], id_field="id")
    with ThreadPoolExecutor(max_workers=4) as pool:
        results = list(pool.map(lambda i: finder.add([{"id": i, "name": "Amazon"}]), range(20)))
    assert results == [[i] for i in range(20)]
    assert finder.stats()["records"] == finder.stats()["generation"] == 20


def test_exhaustive_pair_budget_and_partition_allowance() -> None:
    finder = Finder(max_exhaustive_pairs=2)
    with pytest.raises(ResourceLimitError) as failure:
        finder.find(["Amazon"] * 3, exhaustive=True)
    assert failure.value.code == "limit.pair_count"
    assert finder.find(["Amazon"] * 3).total_matches == 3
    partitioned = Finder(
        schema=Schema(partition_by=["tenant"], fields={"name": Text()}), max_exhaustive_pairs=0
    )
    assert (
        partitioned.find(
            [{"tenant": i, "name": "Amazon"} for i in range(3)], exhaustive=True
        ).total_matches
        == 0
    )


def test_exact_baseline_survives_unknown_semantic_tokens() -> None:
    finder = Finder(
        schema=Schema(fields={"text": Text(mode="semantic")}), model_path=TINY, offline=True
    )
    finder.add([{"text": "hello world"}, {"text": "different unknown"}])
    union = finder.search({"text": "hello world"})
    oracle = finder.search({"text": "hello world"}, exhaustive=True)
    assert union.matches == oracle.matches
    assert len(union.matches) == 1
    match = union.matches[0]
    assert match.kind == "exact"
    assert match.score == match.coverage == match.field_scores["text"] == 1.0
    assert finder.find([{"text": "hello world"}] * 2).total_matches == 1
    assert finder.find([{"text": "hello world"}] * 2, exhaustive=True).total_matches == 1


@pytest.mark.parametrize("minimum", [0.0, -1.0, 1.0000000001, float("nan"), float("inf"), 1e-300])
@pytest.mark.parametrize("offline", [False, True])
def test_invalid_threshold_never_resolves_model(
    monkeypatch: pytest.MonkeyPatch, minimum: float, offline: bool
) -> None:
    def forbidden_load(*args: object, **kwargs: object) -> None:
        pytest.fail("invalid options must fail before loading the model")

    monkeypatch.setattr("univo.models._load", forbidden_load)
    finder = Finder(schema=Schema(fields={"text": Text(mode="semantic")}), offline=offline)
    with pytest.raises(InvalidParameterError) as failure:
        finder.find([{"text": "online"}], min_score=minimum)
    assert failure.value.code == "parameter.threshold"
    with pytest.raises(InvalidParameterError) as failure:
        finder.search({"text": "online"}, min_score=minimum)
    assert failure.value.code == "parameter.threshold"
    assert finder.stats()["records"] == 0
    assert not finder.config()["model_loaded"]


def test_oversized_object_key_fails_before_child_path_allocation() -> None:
    finder = Finder(schema=Schema(fields={"v": Exact()}, max_selected_bytes=32))
    before = finder.stats()
    with pytest.raises(ResourceLimitError) as failure:
        finder.add([{"v": {"x" * (1 << 20): 1}}])
    assert failure.value.code == "limit.record_size"
    # Early refusal points to the containing object, without copying the huge key into a path.
    assert failure.value.path == "v"
    assert failure.value.record_index == 0
    assert finder.stats() == before


def test_semantic_candidate_find_requires_explicit_scan_budget() -> None:
    schema = Schema(fields={"text": Text(mode="semantic")})
    records = [{"text": "online"}, {"text": "cloud"}, {"text": "payments"}]
    finder = Finder(schema=schema, model_path=TINY, offline=True, max_semantic_comparisons=8)
    for limit in (0, 10):
        with pytest.raises(ResourceLimitError) as failure:
            finder.find(records, limit=limit, max_entries=0)
        assert failure.value.code == "limit.semantic_comparisons"
        assert failure.value.details["requested"] == 9
        assert finder.stats()["records"] == 0
    allowed = Finder(schema=schema, model_path=TINY, offline=True, max_semantic_comparisons=9)
    assert allowed.find(records).matches == allowed.find(records, exhaustive=True).matches
    assert allowed.config()["max_semantic_comparisons"] == 9


def test_semantic_scan_budget_respects_partitions_and_field_count() -> None:
    schema = Schema(
        partition_by=["tenant"],
        fields={
            "one": Text(mode="semantic"),
            "two": Text(mode="semantic"),
        },
    )
    records = [{"tenant": i // 2, "one": "online", "two": "cloud"} for i in range(3)]
    # Two fields, partitions of sizes 2 and 1: (2*2 + 1*1) * 2 = 10 entries.
    blocked = Finder(schema=schema, model_path=TINY, offline=True, max_semantic_comparisons=9)
    with pytest.raises(ResourceLimitError) as failure:
        blocked.find(records)
    assert failure.value.details["requested"] == 10
    allowed = Finder(schema=schema, model_path=TINY, offline=True, max_semantic_comparisons=10)
    assert allowed.find(records).total_matches == 1


def test_quality_profile_runner_preserves_every_critical_hard_gate() -> None:
    from quality_profiles import evaluate

    corpus = pathlib.Path(__file__).resolve().parents[1] / "fixtures" / "critical" / "cases.jsonl"
    for rows, pairs, failures in (
        evaluate(corpus, "lexical", TINY),
        evaluate(corpus, "semantic", TINY),
    ):
        assert failures == []
        assert len(rows) == len(pairs) == 178


def test_semantic_cache_is_shared_and_counts_normalized_texts() -> None:
    finder = Finder(
        schema=Schema(fields={"text": Text(mode="semantic")}), model_path=TINY, offline=True
    )
    assert finder.stats()["embedding_cache_bytes"] == 0
    finder.add([{"text": "ONLINE"}])
    assert finder.stats()["embedding_cache_misses"] == 1
    first = finder.search({"text": "online", "unused": "before"})
    second = finder.search({"text": "ONLINE", "unused": "after"})
    assert first.matches[0].score == second.matches[0].score
    assert first.matches[0].kind == second.matches[0].kind
    assert first.matches[0].right_id == second.matches[0].right_id
    assert first.matches[0].reasons != second.matches[0].reasons
    finder.find([{"text": "online"}, {"text": "ONLINE"}])
    stats = finder.stats()
    assert stats["embedding_cache_misses"] == 1
    assert stats["embedding_cache_hits"] == 3
    assert stats["embedding_cache_entries"] == 1
    maximum = finder.config()["embedding_cache_bytes"]
    assert isinstance(maximum, int)
    assert 0 < stats["embedding_cache_bytes"] <= maximum


def test_cache_reuses_only_unchanged_semantic_fields() -> None:
    finder = Finder(
        schema=Schema(fields={"one": Text(mode="semantic"), "two": Text(mode="semantic")}),
        model_path=TINY,
        offline=True,
    )
    finder.add([{"one": "online", "two": "cloud"}])
    finder.search({"one": "online", "two": "payments"})
    assert finder.stats()["embedding_cache_misses"] == 3
    assert finder.stats()["embedding_cache_hits"] == 1
    finder.search({"one": "online", "two": "payments"})
    assert finder.stats()["embedding_cache_misses"] == 3
    assert finder.stats()["embedding_cache_hits"] == 3


@pytest.mark.parametrize("budget", [0, 1, 512])
def test_cache_budget_preserves_matches_and_can_disable_retention(budget: int) -> None:
    schema = Schema(fields={"text": Text(mode="semantic")})
    cached = Finder(schema=schema, model_path=TINY, offline=True, embedding_cache_bytes=budget)
    plain = Finder(schema=schema, model_path=TINY, offline=True, embedding_cache_bytes=0)
    records = [{"text": "online"}, {"text": "cloud"}, {"text": "unknown"}]
    assert cached.find(records).matches == plain.find(records).matches
    assert (
        cached.find(records, exhaustive=True).matches
        == plain.find(records, exhaustive=True).matches
    )
    assert cached.stats()["embedding_cache_bytes"] <= budget
    if budget < 512:
        assert cached.stats()["embedding_cache_entries"] == 0


@pytest.mark.parametrize("budget", [-1, True, 0.5, 2**63])
def test_invalid_cache_budget_fails_at_construction(budget: int) -> None:
    with pytest.raises(InvalidParameterError):
        Finder(embedding_cache_bytes=budget)


def test_an_acronym_matches_the_words_it_abbreviates() -> None:
    finder = Finder(schema=Schema(id_field="id", fields={"name": Text()}))
    finder.add(
        [
            {"id": "long", "name": "National Institute for Occupational Safety and Health"},
            {"id": "other", "name": "National Health Service"},
        ]
    )
    report = finder.search({"id": "short", "name": "N.I.O.S.H."})
    assert [(m.right_id, m.reasons) for m in report.matches] == [("long", ["name: acronym"])]
    assert report.matches[0].score == pytest.approx(0.9)
    # Three letters name too many organizations to count as evidence.
    assert finder.search({"id": "nhs", "name": "NHS"}).matches == ()


def test_names_with_distinct_words_score_lower_and_conflict() -> None:
    finder = Finder(schema=Schema(id_field="id", fields={"name": Text()}), offline=True)
    template = finder.find(
        [
            {"id": "a", "name": "National Institute of Epidemiology"},
            {"id": "b", "name": "National Institute of Oncology"},
        ],
        min_score=0.01,
    ).matches
    extended = finder.find(
        [
            {"id": "a", "name": "National Institute of Oncology"},
            {"id": "b", "name": "National Institute of Oncology Research"},
        ],
        min_score=0.01,
    ).matches
    assert template[0].conflicts == ["name"]
    assert extended[0].conflicts == []
    assert template[0].score < extended[0].score


def _edits(left: str, right: str) -> int:
    row = list(range(len(right) + 1))
    for at, letter in enumerate(left, 1):
        above, row[0] = row[0], at
        for place, other in enumerate(right, 1):
            above, row[place] = (
                row[place],
                min(above + (letter != other), row[place] + 1, row[place - 1] + 1),
            )
    return row[-1]


@pytest.mark.parametrize("threads", [1, 4])
def test_edit_mode_scores_by_edit_distance_at_any_length(
    threads: int, tmp_path: pathlib.Path
) -> None:
    article = "Oil prices rose on Monday after two producers cut their exports by a tenth. " * 3
    texts = [
        article,
        article.replace("Monday", "Tuesday").replace("tenth", "third"),
        article[:-20],
        article.upper(),
        "Invoice 10482",
        "Invoice 10483",
        "Institut national de la santé",
        "Institut national de la sante et de la recherche",
    ]
    rows = [{"row": row, "text": text} for row, text in enumerate(texts)]
    schema = Schema(id_field="row", fields={"text": Text(mode="edit")})
    finder = Finder(schema=schema, threads=threads, offline=True)
    folded = [text.casefold() for text in texts]
    expected = {}
    for right in range(len(texts)):
        for left in range(right):
            longest = max(len(texts[left]), len(texts[right]))
            score = 1 - _edits(folded[left], folded[right]) / longest
            if score >= 0.85:
                expected[left, right] = pytest.approx(score, abs=1e-6)
    for exhaustive in (False, True):
        report = finder.find(rows, min_score=0.85, exhaustive=exhaustive)
        found = {(m.left_id, m.right_id): m.score for m in report.matches}
        assert found == expected
        assert len(found) == 6
        reasons = {reason for m in report.matches for reason in m.reasons if "normal" not in reason}
        assert reasons <= {"text: edit_distance", "text: exact"}
        assert not any(m.conflicts for m in report.matches)

    # One query, before and after a snapshot.
    finder.add(rows)
    query = {"row": "query", "text": article.replace("Monday", "Friday")}
    before = finder.search(query, min_score=0.85).matches
    assert {m.right_id for m in before} == {0, 1, 2, 3}
    finder.save(tmp_path / "index")
    assert Finder.load(tmp_path / "index").search(query, min_score=0.85).matches == before


@pytest.mark.parametrize("min_score", [1e-3, 1e-9])
def test_edit_mode_takes_the_smallest_minimum(min_score: float) -> None:
    # The lengths that such a score allows are billions: only those held count.
    texts = ["hello world", "xyz", "hello " * 40]
    finder = Finder(schema=Schema(fields={"text": Text(mode="edit")}), offline=True)
    rows = [{"text": text} for text in texts]
    exhaustive = finder.find(rows, min_score=min_score, exhaustive=True)
    assert finder.find(rows, min_score=min_score).matches == exhaustive.matches
    finder.add(rows)
    found = finder.search({"text": "hello"}, min_score=min_score).matches
    assert [match.right_id for match in found] == [0, 2]


@pytest.mark.parametrize("threads", [1, 4])
def test_edit_mode_pairs_texts_of_any_length_together(threads: int) -> None:
    # Above 32,767 characters, texts are compared apart from the others.
    rng = random.Random(4)
    words = ["".join(rng.choice("abcdefgh") for _ in range(rng.randint(2, 9))) for _ in range(400)]

    def text(length: int) -> str:
        return " ".join(rng.choice(words) for _ in range(length // 3))[:length]

    def damaged(text: str, edits: int) -> str:
        letters = list(text)
        for _ in range(edits):
            letters[rng.randrange(len(letters))] = "z"
        return "".join(letters)

    huge, large = text(40_000), text(32_767)
    texts = [text(rng.choice([30, 90, 600, 1_500])) for _ in range(40)]
    texts += [damaged(text, len(text) // 12) for text in texts[:20]]
    texts += [huge, damaged(huge, 900), huge[:36_000], text(40_000)]
    texts += [large, large + "z", damaged(large, 500) + "zz"]
    rows = [{"row": row, "text": text, "tenant": "a"} for row, text in enumerate(texts)]
    rows.append({"row": len(rows), "text": huge, "tenant": "b"})
    schema = Schema(id_field="row", fields={"text": Text(mode="edit")}, partition_by=["tenant"])
    finder = Finder(schema=schema, threads=threads, offline=True)
    found = finder.find(rows, min_score=0.85)
    assert found.matches == finder.find(rows, min_score=0.85, exhaustive=True).matches
    # The copies, and three pairs of each of the two longest texts.
    assert found.total_matches == 20 + 3 + 3


def test_edit_mode_has_no_rule_on_acronyms_or_distinct_words() -> None:
    names = [
        "National Institute of Epidemiology",
        "National Institute of Oncology",
        "National Institute for Occupational Safety and Health",
        "NIOSH",
    ]
    rows = [{"name": name} for name in names]
    finder = Finder(schema=Schema(fields={"name": Text(mode="edit")}), offline=True)
    matches = finder.find(rows, min_score=0.75).matches
    assert [(m.left_id, m.right_id, m.conflicts) for m in matches] == [(0, 1, [])]
    expected = 1 - _edits(names[0].casefold(), names[1].casefold()) / len(names[0])
    assert matches[0].score == pytest.approx(expected)


def test_search_options_are_keyword_only_and_reasons_use_documented_signals() -> None:
    finder = Finder(fields=["name"], offline=True)
    finder.add([{"name": "Amazon"}, {"name": "Amiazon"}])
    with pytest.raises(TypeError):
        finder.search({"name": "Amazon"}, 5)  # type: ignore[call-arg]
    report = finder.search({"name": "Amazon"}, limit=5)
    signals = {"missing", "edit_distance", "trigrams", "exact", "keys", "semantic", "acronym"}
    reasons = [reason for match in report.matches for reason in match.reasons]
    assert reasons
    for reason in reasons:
        path, _, signal = reason.partition(": ")
        assert path == "name"
        assert signal in signals or signal.startswith("normalized ("), reason


@pytest.mark.parametrize("by_probability", [False, True])
def test_matches_hold_their_own_lists_of_shared_names(by_probability: bool) -> None:
    finder = Finder(
        schema=Schema(
            fields={"name": Text(mode="lexical"), "code": Exact()},
            id_field="id",
        ),
        offline=True,
    )
    rows = [
        {"id": 1, "name": "Marie Curie", "code": "a"},
        {"id": 2, "name": "marie curie", "code": "a"},
        {"id": 3, "name": "marie curia", "code": "a"},
        {"id": 4, "name": "MARIE CURIE", "code": "a"},
    ]
    # Others, for the weights to be learned from.
    words = ["lyon", "nantes", "quimper", "bordeaux", "toulouse", "vichy", "zurich"]
    rows += [
        {"id": 10 + n, "name": f"{words[n % 7]} {words[n // 7]}", "code": f"c{n}"}
        for n in range(49)
    ]
    if by_probability:
        report = finder.find(rows, limit=10_000, min_probability=0.01)
    else:
        report = finder.find(rows, limit=10_000, min_score=0.5)
    matches = {(m.left_id, m.right_id): m for m in report.matches}
    assert len(matches) == report.total_matches >= 3
    first, second = matches[1, 2], matches[1, 4]
    assert first.kind == second.kind == "exact"
    exact = ["name: edit_distance", "code: exact", "name: normalized (case)"]
    assert first.reasons == second.reasons == exact
    assert matches[1, 3].reasons == exact[:2]
    assert matches[1, 3].kind == "candidate"
    assert matches[1, 3].field_scores["name"] == pytest.approx(10 / 11)
    # The same strings, in lists and dicts of their own.
    assert all(a is b for a, b in zip(first.reasons, second.reasons, strict=True))
    first.reasons.clear()
    first.field_scores.clear()
    first.conflicts.append("name")
    assert second.reasons == exact
    assert list(second.field_scores) == ["name", "code"]
    assert second.conflicts == []


def test_the_reported_versions_are_the_native_ones() -> None:
    config = Finder().config()
    assert (config["scoring_version"], config["search_version"], config["normalizer_version"]) == (
        _univo.SCORING_VERSION,
        _univo.SEARCH_VERSION,
        _univo.NORMALIZER_VERSION,
    )
    assert _univo.SCORING_VERSION == 4


def test_large_batches_are_prepared_the_same_whatever_the_threads() -> None:
    records = [
        {"id": row, "address": {"city": f"Città {row % 7}", "zip": row % 90}, "name": f"Nom {row}"}
        for row in range(20_000)
    ]
    schema = Schema(
        id_field="id",
        partition_by=["address.zip"],
        fields={"name": Text(), "address.city": Text()},
    )
    single, several = (Finder(schema=schema, threads=threads, offline=True) for threads in (1, 4))
    ids = list(range(len(records)))
    # A generator is read a window at a time, without its length.
    assert single.add(records) == several.add(record for record in records) == ids
    for row in (0, 8191, 8192, 19_999):
        query = {**records[row], "id": -1}
        report = several.search(query)
        assert report.matches[0].right_id == row
        assert report.matches == single.search(query).matches


@pytest.mark.parametrize("threads", [1, 4])
@pytest.mark.parametrize("position", [0, 1, 600, 8191, 8192, 8999])
def test_a_report_locates_the_first_invalid_record(threads: int, position: int) -> None:
    schema = Schema(id_field="id", fields={"name": Text()})
    finder = Finder(schema=schema, threads=threads, offline=True)
    # Neither the text of a name nor, for the second, a value at all.
    for invalid in (5, object()):
        records: list[dict[str, object]] = [{"id": row, "name": f"n{row}"} for row in range(9000)]
        records[position]["name"] = invalid
        records[-1]["name"] = invalid
        for report in (finder.find, finder.group):
            with pytest.raises(InvalidRecordError) as caught:
                report(records)
            assert caught.value.record_index == position


def _failing_after(records: list[dict[str, object]]) -> Iterator[dict[str, object]]:
    yield from records
    raise RuntimeError("source")


def test_the_first_invalid_record_of_a_large_batch_is_reported() -> None:
    schema = Schema(id_field="id", fields={"name": Text()})
    for threads in (1, 4):
        finder = Finder(schema=schema, threads=threads, offline=True)
        records: list[dict[str, object]] = [{"id": row, "name": f"n{row}"} for row in range(9000)]
        # Record 700 cannot be converted; 600 can, but its name is not text.
        records[700]["name"] = object()
        records[600]["name"] = 5
        with pytest.raises(InvalidRecordError) as caught:
            finder.add(records)
        assert caught.value.record_index == 600
        records[600]["name"] = "valid"
        with pytest.raises(InvalidRecordError) as caught:
            finder.add(records)
        assert caught.value.record_index == 700

        with pytest.raises(RuntimeError, match="source"):
            finder.add(_failing_after(records[:600]))
        # A repeated ID refuses the batch; its other IDs stay free.
        records[700]["name"] = "valid"
        records[8999]["id"] = 3
        with pytest.raises(DuplicateIdError) as duplicate:
            finder.add(records)
        assert duplicate.value.record_index == 8999
        assert finder.stats()["records"] == 0
        records[8999]["id"] = 8999
        assert len(finder.add(records)) == 9000


def test_inputs_that_iterate_over_something_else_are_refused() -> None:
    class Frame:
        columns = ("name", "names")

        def __iter__(self) -> Iterator[str]:
            return iter(self.columns)

    finder = Finder(id_field="id", fields=["name"])
    for records in ({"name": ["a"], "names": ["b"]}, "abc", Frame()):
        for method in (finder.find, finder.group, finder.add, finder.upsert):
            with pytest.raises(InvalidParameterError, match="records"):
                method(records)
    assert finder.stats()["records"] == 0


def test_a_schema_that_is_not_a_schema_is_refused() -> None:
    with pytest.raises(InvalidParameterError, match=r"univo\.Schema"):
        Finder(schema={"name": Text()})  # type: ignore[arg-type]


def test_an_unsupported_value_is_named_by_its_type() -> None:
    with pytest.raises(InvalidRecordError, match=r"`datetime\.date`"):
        Finder(fields=["born"]).add([{"born": datetime.date(2020, 1, 1)}])


def test_an_interruption_is_not_hidden_by_an_invalid_record() -> None:
    def rows() -> Iterator[dict[str, object]]:
        yield {"name": 3}
        raise KeyboardInterrupt

    with pytest.raises(KeyboardInterrupt):
        Finder(fields=["name"]).add(rows())


def test_a_report_leaves_its_temporary_index_empty(monkeypatch: pytest.MonkeyPatch) -> None:
    schema = Schema(fields={"name": Text(mode="lexical")}, id_field="id")
    finder = Finder(schema=schema, max_records=10)
    finder.add([{"id": 9, "name": "Martin"}])
    new_index = finder._new_index
    made: list[_univo.Index] = []

    def capture(**options: bool) -> _univo.Index:
        made.append(new_index(**options))
        return made[-1]

    monkeypatch.setattr(finder, "_new_index", capture)
    records = [{"id": number, "name": "Anna Martin"} for number in range(3)]
    by_score = finder.find(records)
    by_probability = finder.find(records, min_probability=0.1)
    groups = finder.group(records)
    assert (by_score.processed, by_probability.processed, groups.processed) == (3, 3, 3)
    assert {(match.left_id, match.right_id) for match in by_score.matches} == {
        (0, 1),
        (0, 2),
        (1, 2),
    }
    assert [index.stats()["records"] for index in made] == [0, 0, 0]
    # The records added to the Finder are not a report's.
    assert finder.stats()["records"] == 1


def test_a_minimum_probability_below_that_of_unlike_records_warns() -> None:
    rng = random.Random(2)
    names = ["".join(rng.choice("abcdefghij") for _ in range(6)) for _ in range(40)]
    records = [{"first": rng.choice(names), "last": rng.choice(names)} for _ in range(300)]
    finder = Finder(fields=["first", "last"], offline=True)

    def warned(min_probability: float, *, exhaustive: bool = False) -> bool:
        report = finder.find(records, min_probability=min_probability, exhaustive=exhaustive)
        return any("agree on no field" in warning for warning in report.warnings)

    assert warned(1e-12)
    assert not warned(1e-12, exhaustive=True)
    assert not warned(0.9999)


def test_a_probability_is_read_like_a_score() -> None:
    class Number:
        """A number of another library, as those of NumPy."""

        def __float__(self) -> float:
            return 0.5

        def __gt__(self, other: float) -> bool:
            return other < 0.5

        def __le__(self, other: float) -> bool:
            return other >= 0.5

    rows = [{"name": "Contoso", "city": "Lyon"}, {"name": "Contoso", "city": "Lyon"}]
    finder = Finder(fields=["name", "city"])
    wanted = finder.find(rows, min_probability=0.5)
    assert finder.find(rows, min_probability=Number()) == wanted  # type: ignore[arg-type]
    for wrong in (True, "0.5", float("nan"), [0.5]):
        with pytest.raises(InvalidParameterError):
            finder.find(rows, min_probability=wrong)  # type: ignore[arg-type]


def test_partition_by_is_not_one_text() -> None:
    with pytest.raises(InvalidParameterError, match="partition_by"):
        Schema(fields={"name": Text()}, partition_by="zip")
