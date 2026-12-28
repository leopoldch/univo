"""Python input/output conveniences around the shared Rust engine."""

from __future__ import annotations

import os
import threading
from collections.abc import Callable, Iterable, Mapping, Sequence
from dataclasses import dataclass, field
from typing import TYPE_CHECKING, Any, Literal, Protocol

from univo import _univo
from univo.errors import UnivoError

RecordId = str | int
#: Two records by ID, and whether they are one entity.
Label = tuple[RecordId, RecordId, bool]
#: How `Finder.merge` keeps one value of a field, by name or by a function of
#: the values that are not missing.
MergeRule = (
    Literal["most_common", "first", "longest", "min", "max", "newest"]
    | Callable[[list[Any]], object]
)


class _Table(Protocol):
    """A table or a series that exports the Arrow C stream, from any library."""

    def __arrow_c_stream__(self, requested_schema: object | None = None) -> object: ...


@dataclass(frozen=True)
class Text:
    mode: Literal["hybrid", "lexical", "semantic", "edit"] = "hybrid"
    weight: float = 1.0
    case_fold: bool = True
    required: bool = False


@dataclass(frozen=True)
class Exact:
    normalizer: Literal["identity", "hostname"] = "identity"
    weight: float = 1.0
    required: bool = False
    conflict: Literal["evidence", "reject"] = "evidence"


@dataclass(frozen=True)
class Schema:
    fields: Mapping[str, Text | Exact]
    id_field: str | None = None
    partition_by: Sequence[str] = ()
    max_fields: int = 64
    max_depth: int = 16
    max_selected_bytes: int = 1 << 20
    _native: _univo.Schema = field(init=False, repr=False, compare=False)

    def __post_init__(self) -> None:
        from types import MappingProxyType

        # A text would be read as one path for each of its characters.
        if isinstance(self.partition_by, str) and len(self.partition_by) > 1:
            raise _univo.invalid_option("partition_by", "a list of paths, not a text")
        fields = dict(self.fields)
        specs: list[_univo.FieldSpec] = []
        for path, options in fields.items():
            if isinstance(options, Text):
                specs.append(
                    (
                        path,
                        "text",
                        options.mode,
                        options.weight,
                        options.required,
                        options.case_fold,
                        "evidence",
                    )
                )
            elif isinstance(options, Exact):
                specs.append(
                    (
                        path,
                        "exact",
                        options.normalizer,
                        options.weight,
                        options.required,
                        False,
                        options.conflict,
                    )
                )
            else:
                raise _univo.invalid_option("fields", "Text or Exact fields")
        native = _univo.Schema(
            specs,
            self.id_field,
            list(self.partition_by),
            (self.max_fields, self.max_depth, self.max_selected_bytes),
        )
        object.__setattr__(self, "fields", MappingProxyType(fields))
        object.__setattr__(self, "partition_by", tuple(self.partition_by))
        object.__setattr__(self, "_native", native)


@dataclass(frozen=True)
class SuggestedSchema:
    """The columns ``suggest_schema`` proposes to compare, and why.

    ``print`` shows it as code to copy and edit. ``schema`` is that schema;
    ``reasons`` says what each of its fields holds, and ``left_out`` why the
    other columns are not compared.
    """

    schema: Schema
    reasons: Mapping[str, str]
    left_out: Mapping[str, str]

    def __str__(self) -> str:
        from json import dumps

        def quoted(text: str) -> str:
            return dumps(text, ensure_ascii=False)

        lines = ["Schema("]
        if self.schema.id_field is not None:
            lines.append(f"    id_field={quoted(self.schema.id_field)},")
        lines.append("    fields={")
        for path, options in self.schema.fields.items():
            kind = type(options).__name__
            lines.append(f"        {quoted(path)}: {kind}(),  # {self.reasons[path]}")
        lines += ["    },", ")"]
        if self.left_out:
            lines.append("# Left out:")
            # A reason may name columns: a line break there would end the comment.
            lines += [
                f"# {quoted(path)}: {' '.join(reason.split())}"
                for path, reason in self.left_out.items()
            ]
        return "\n".join(lines)


def suggest_schema(records: Iterable[object] | _Table) -> SuggestedSchema:
    """Propose the fields to compare, from what the columns of ``records`` hold.

    Reads the records once, locally and without a model. The suggestion knows
    the shape of the values, not their meaning: read it before you use it.
    """
    _check_records(records)
    fields: dict[str, Text | Exact] = {}
    reasons: dict[str, str] = {}
    left_out: dict[str, str] = {}
    id_field = None
    for path, use, reason in _univo.suggest_fields(records):
        if use == "id":
            id_field = path
        elif use == "left_out":
            left_out[path] = reason
        else:
            fields[path] = Text() if use == "text" else Exact()
            reasons[path] = reason
    if not fields:
        raise _univo.invalid_option(
            "records",
            ("records with a column to compare" if left_out or id_field else "a table with records")
            + "".join(f"; `{path}`: {reason}" for path, reason in list(left_out.items())[:10]),
        )
    return SuggestedSchema(Schema(fields=fields, id_field=id_field), reasons, left_out)


# Candidate pairs below which learned weights are reported as unreliable.
_LEARNABLE_PAIRS = 200

# Labels that all say one entity, from which this is reported.
_ONE_SIDED = 10

# Labels left out, of one entity, and of two.
_LabelsUse = tuple[int, int, int]
_NO_LABELS: _LabelsUse = (0, 0, 0)


@dataclass(frozen=True)
class Match:
    left_id: RecordId
    right_id: RecordId
    score: float
    kind: Literal["exact", "candidate"]
    field_scores: dict[str, float | None]
    reasons: list[str]
    conflicts: list[str]
    coverage: float
    probability: float | None = None
    weight: float | None = None
    field_weights: dict[str, float | None] | None = None


@dataclass(frozen=True)
class Weights:
    """What each field's similarity weighs, learned from the records.

    ``fields`` gives, for each field, the bits its similarity adds to a pair
    when the two values are ``equal``, ``close``, ``partial`` or
    ``different``. ``prior`` is the bits before any evidence.
    """

    prior: float
    fields: dict[str, dict[str, float]]


@dataclass(frozen=True)
class Report:
    """Pairs, and how they were found.

    ``matches`` is made when it is first read. A report is also a table of
    its matches for any library that reads the Arrow C stream, without making
    them: ``polars.DataFrame(report)``, ``pyarrow.table(report)``.
    """

    matches: tuple[Match, ...]
    processed: int
    total_matches: int
    candidates: int
    generation: int
    config_fingerprint: str
    search_profile: Literal["exhaustive", "bounded", "approximate"]
    candidate_truncated: bool
    output_truncated: bool
    warnings: tuple[str, ...]
    weights: Weights | None = None

    if not TYPE_CHECKING:  # Or every misspelled attribute would have a type.

        def __getattr__(self, name: str) -> object:
            found = self.__dict__.get("_found")
            if name != "matches" or found is None:
                raise AttributeError(f"{type(self).__name__!r} object has no attribute {name!r}")
            # Threads that read it together get the same tuple.
            return self.__dict__.setdefault("matches", found.build(Match))

    def __dir__(self) -> list[str]:
        return sorted({*super().__dir__(), "matches"} - {"_found"})

    def __getstate__(self) -> dict[str, object]:
        state = {**self.__dict__, "matches": self.matches}
        state.pop("_found", None)
        return state

    def __arrow_c_stream__(self, requested_schema: object | None = None) -> object:
        """The matches as a table. The types are always those documented."""
        found: _univo.Matches | None = self.__dict__.get("_found")
        if found is None:
            raise _univo.invalid_option(
                "report",
                "a report as a Finder returned it, not a copy, to make a table: filter the "
                "table instead",
            )
        return found.stream()


@dataclass(frozen=True)
class Group:
    """Records every pair of which reaches ``min_score`` without a veto.

    A group proposes records to review together; it is not a proof that they
    describe one entity. ``min_score`` is the lowest score among its pairs.

    With ``min_probability``, a group may hold pairs below the minimum, and
    ``probability`` is the mean over all its pairs.
    """

    members: tuple[RecordId, ...]
    min_score: float
    probability: float | None = None


@dataclass(frozen=True)
class Groups:
    """Groups of a temporary dataset, from ``Finder.group``.

    ``exact`` holds records equal on every selected field after
    normalization. ``groups`` holds conservative groups: a record joins only
    when every pair with the members qualifies, so records linked only
    through others stay apart (``split_pairs`` counts such pairs). Groups
    depend on the order in which pairs are considered: strongest first, then
    input position. With ``min_probability``, ``groups`` holds proposed
    entities instead, and ``weights`` what was learned.
    """

    exact: tuple[tuple[RecordId, ...], ...]
    groups: tuple[Group, ...]
    processed: int
    qualifying_pairs: int
    split_pairs: int
    candidates: int
    config_fingerprint: str
    search_profile: Literal["exhaustive", "bounded", "approximate"]
    candidate_truncated: bool
    warnings: tuple[str, ...]
    weights: Weights | None = None


@dataclass(frozen=True)
class MergedRecord:
    """The record proposed for a group by ``Finder.merge``.

    ``record`` holds one value for each field, ``None`` when no member has
    one, and the ID of the first member. ``sources`` gives, for each field but
    the ID, the members that hold the value kept, and ``discarded`` the other
    values, for the fields that have some.
    """

    members: tuple[RecordId, ...]
    record: dict[str, Any]
    sources: dict[str, tuple[RecordId, ...]]
    discarded: dict[str, tuple[Any, ...]]


@dataclass(frozen=True)
class Decision:
    """Outcome of ``Finder.check_or_add``.

    ``status`` is ``"inserted"`` when no stored record reached ``min_score``,
    ``"matched"`` when a stored record is equal on every selected field after
    normalization, and ``"review"`` when records reach ``min_score`` without
    being equal. ``id`` is the inserted record's ID, ``None`` otherwise.
    ``report`` holds the matches the decision was based on.
    """

    status: Literal["inserted", "matched", "review"]
    id: RecordId | None
    report: Report


def _check_records(records: object) -> None:
    """Refuse the inputs whose iteration gives keys, column names or characters."""
    if isinstance(records, (str, Mapping)) or (
        hasattr(records, "columns") and not hasattr(records, "__arrow_c_stream__")
    ):
        raise _univo.invalid_option(
            "records",
            "a table that exports the Arrow C stream, or an iterable of records, such as "
            "a list of dicts, one per row",
        )


class Finder:
    """Local matching. Defaults use lexical hybrid evidence (policy generic-v1).

    ``min_score`` ranks candidates, without a calibrated identity decision.
    ``find`` uses a temporary index. ``add``, ``upsert``, ``remove`` and
    ``check_or_add`` change the stored index. A Finder is safe to share
    between threads: searches run in parallel, changes one at a time.
    """

    def __init__(
        self,
        *,
        fields: Sequence[str] | None = None,
        id_field: str | None = None,
        schema: Schema | None = None,
        model: str | None = None,
        model_path: str | os.PathLike[str] | None = None,
        hub_url: str | None = None,
        offline: bool = False,
        cache_dir: str | os.PathLike[str] | None = None,
        threads: int | None = None,
        max_records: int = 100_000,
        max_exhaustive_pairs: int = 1_000_000,
        max_semantic_comparisons: int = 1_000_000,
        embedding_cache_bytes: int = 4 << 20,
        retrieval: Literal["exact", "hnsw"] = "exact",
        ann_ef_search: int = 512,
        ann_max_candidates: int = 1024,
    ) -> None:
        if schema is not None and (fields is not None or id_field is not None):
            raise _univo.invalid_option("schema", "exclusive of fields and id_field")
        if schema is not None and not isinstance(schema, Schema):
            raise _univo.invalid_option("schema", "a univo.Schema")
        if fields is None and id_field is not None and schema is None:
            raise _univo.invalid_option("id_field", "used with fields or schema")
        if model is not None and model_path is not None:
            raise _univo.invalid_option("model", "exclusive of model_path")
        if threads is not None and (type(threads) is not int or threads < 1):
            raise _univo.invalid_option("threads", "a positive integer or None")
        if type(max_records) is not int or not 0 < max_records <= 2**32 - 1:
            raise _univo.invalid_option("max_records", "an integer in [1, 2**32 - 1]")
        if fields is not None:
            if isinstance(fields, str) or len(set(fields)) != len(fields):
                raise _univo.invalid_option("fields", "a sequence of distinct paths")
            schema = Schema(fields={path: Text() for path in fields}, id_field=id_field)
        if type(max_exhaustive_pairs) is not int or not 0 <= max_exhaustive_pairs <= 2**63 - 1:
            raise _univo.invalid_option("max_exhaustive_pairs", "an integer in [0, 2**63 - 1]")
        if (
            type(max_semantic_comparisons) is not int
            or not 0 <= max_semantic_comparisons <= 2**63 - 1
        ):
            raise _univo.invalid_option("max_semantic_comparisons", "an integer in [0, 2**63 - 1]")
        if type(embedding_cache_bytes) is not int or not 0 <= embedding_cache_bytes <= 2**63 - 1:
            raise _univo.invalid_option("embedding_cache_bytes", "an integer in [0, 2**63 - 1]")
        if not isinstance(retrieval, str) or retrieval not in ("exact", "hnsw"):
            raise _univo.invalid_option("retrieval", "exact or hnsw")
        for name, value, maximum in (
            ("ann_ef_search", ann_ef_search, 8192),
            ("ann_max_candidates", ann_max_candidates, 100_000),
        ):
            if type(value) is not int or not 1 <= value <= maximum:
                raise _univo.invalid_option(name, f"an integer in [1, {maximum}]")
        self._retrieval = retrieval
        self._ann_ef_search = ann_ef_search
        self._ann_max_candidates = ann_max_candidates
        self._ann = (ann_ef_search, ann_max_candidates) if retrieval == "hnsw" else None
        self._embedding_cache_bytes = embedding_cache_bytes
        self._embedding_cache: _univo.EmbeddingCache | None = None
        self._max_semantic_comparisons = max_semantic_comparisons
        self._max_exhaustive_pairs = max_exhaustive_pairs
        self._schema = schema
        self._native_schema = _univo.Schema() if schema is None else schema._native
        self._resolved_ref: str | None = None
        self._model_ref = "default" if model is None else model
        if model_path is not None:
            path = os.fspath(model_path)
            self._model_ref = path if path.startswith("file://") else os.path.abspath(path)
        _univo.validate_model(self._model_ref)
        self._hub_url = hub_url
        self._offline = offline
        self._cache_dir = None if cache_dir is None else os.fspath(cache_dir)
        self._threads = _univo.available_threads() if threads is None else threads
        self._pool: _univo.WorkerPool | None = None
        self._max_records = max_records
        self._model: _univo.Model | None = None
        self._index: _univo.Index | None = None
        self._lock = threading.RLock()

    def _resolve_model(self) -> None:
        if self._native_schema.needs_model and self._model is None:
            from univo.models import _load

            self._model = _load(
                self._resolved_ref or self._model_ref,
                hub_url=self._hub_url,
                offline=self._offline,
                cache_dir=self._cache_dir,
            )
        if (
            self._native_schema.needs_model
            and self._embedding_cache_bytes
            and self._embedding_cache is None
        ):
            assert self._model is not None
            self._embedding_cache = _univo.EmbeddingCache(self._model, self._embedding_cache_bytes)

    def _worker_pool(self) -> _univo.WorkerPool | None:
        """The Finder's worker pool, shared by all its indexes and created
        once. Its threads start only at the first semantic encoding or the
        first report large enough to run in parallel."""
        if self._pool is None and (self._threads > 1 or self._native_schema.needs_model):
            self._pool = _univo.WorkerPool(self._threads)
        return self._pool

    def _new_index(self, *, exhaustive: bool = False, temporary: bool = False) -> _univo.Index:
        """An empty index; a ``temporary`` one serves a single report."""
        self._resolve_model()
        return _univo.Index(
            self._native_schema,
            self._max_records,
            self._model,
            self._worker_pool(),
            self._embedding_cache,
            None if exhaustive else self._ann,
            temporary,
        )

    def _persistent_index(self) -> _univo.Index:
        """The stored index, created on first use. Native calls on it run
        outside ``self._lock``: the index orders them itself."""
        with self._lock:
            if self._index is None:
                self._index = self._new_index()
            return self._index

    def add(self, records: Iterable[object] | _Table) -> list[RecordId]:
        """Validate and encode a bounded batch, then atomically append it."""
        _check_records(records)
        return self._persistent_index().add(records)

    def upsert(self, records: Iterable[object] | _Table) -> list[RecordId]:
        """Atomically replace or insert a bounded batch by typed external ID."""
        self._native_schema.check_mutation("upsert")
        _check_records(records)
        return self._persistent_index().upsert(records)

    def remove(self, ids: Iterable[RecordId]) -> list[RecordId]:
        """Remove active IDs atomically; return IDs absent at batch start."""
        if isinstance(ids, (str, Mapping)) or hasattr(ids, "columns"):
            raise _univo.invalid_option(
                "ids", 'an iterable of IDs, such as a list or the column of a table, df["id"]'
            )
        with self._lock:
            index = self._index
        if index is None:
            return self._native_schema.missing_ids(ids, self._max_records)
        return index.remove(ids)

    def check_or_add(
        self,
        record: object,
        *,
        min_score: float = 0.8,
        limit: int = 10,
        max_entries: int | None = None,
        exhaustive: bool = False,
    ) -> Decision:
        """Search for ``record`` and add it only if nothing reaches ``min_score``.

        The search and the insertion are one atomic step for this Finder:
        concurrent calls in this process never both insert a duplicate. It
        does not coordinate other processes or an external database, and a
        bounded search without matches is not a proof that none exist.
        """
        min_score = self._validate_options(min_score, limit, max_entries)
        outcome = self._persistent_index().check_or_add(
            record, min_score, limit, self._entries(max_entries), exhaustive
        )
        return Decision(
            status=outcome["decision"],
            id=outcome["id"],
            report=self._report(outcome["report"], exhaustive),
        )

    def find(
        self,
        records: Iterable[object] | _Table,
        *,
        min_score: float = 0.8,
        limit: int = 1000,
        max_entries: int | None = None,
        exhaustive: bool = False,
        min_probability: float | None = None,
        labels: Iterable[Label] = (),
    ) -> Report:
        """Report unordered pairs from a temporary dataset, without storing it.

        With ``min_probability``, pairs are decided by weights learned from
        ``records`` themselves, without labels: each match then has a
        ``probability``, and ``min_score`` is not used. ``labels``, pairs
        known to be one entity or not, correct those weights: ``suggest``
        gives the most useful pairs to label.
        """
        return self._pairs(
            (records,), min_score, limit, max_entries, exhaustive, min_probability, labels
        )

    def link(
        self,
        left: Iterable[object] | _Table,
        right: Iterable[object] | _Table,
        *,
        min_score: float = 0.8,
        limit: int = 1000,
        max_entries: int | None = None,
        exhaustive: bool = False,
        min_probability: float | None = None,
        labels: Iterable[Label] = (),
    ) -> Report:
        """Report pairs of a record of ``left`` and one of ``right``, storing neither.

        Records of one source are never paired with each other, and the same
        ID in both names two records. ``left_id`` is an ID of ``left`` and
        ``right_id`` one of ``right``. Options are those of ``find``.
        """
        return self._pairs(
            (left, right), min_score, limit, max_entries, exhaustive, min_probability, labels
        )

    def suggest(
        self,
        records: Iterable[object] | _Table,
        right: Iterable[object] | _Table | None = None,
        *,
        limit: int = 10,
        labels: Iterable[Label] = (),
    ) -> Report:
        """The pairs of ``records`` whose labels would teach the most.

        Weights are learned from the records and ``labels`` as in ``find``;
        the pairs they are least certain of come first, without those already
        labelled. Say whether each is one entity, add the answers to
        ``labels``, and ask again or call ``find``, ``link`` or ``group``.
        With ``right``, pairs are those ``link`` would report. Nothing is
        stored, and a suggested pair is a question, not a match.
        """
        self._validate_options(1.0, limit, None)
        index, stored = self._indexed((records,) if right is None else (records, right), False)
        used = index.set_labels(self._labels(labels, True))
        result = index.suggest(limit, self._max_semantic_comparisons)
        result["generation"] = 0 if stored is None else stored.stats()["generation"]
        return self._report(result, False, used)

    def _pairs(
        self,
        sources: tuple[Iterable[object] | _Table, ...],
        min_score: float,
        limit: int,
        max_entries: int | None,
        exhaustive: bool,
        min_probability: float | None,
        labels: Iterable[Label],
    ) -> Report:
        """The report of one source, or of two to link."""
        min_score = self._validate_options(min_score, limit, max_entries)
        self._check_probability(min_probability)
        labels = self._labels(labels, min_probability is not None)
        index, stored = self._indexed(sources, exhaustive)
        budgets = (self._max_exhaustive_pairs, self._max_semantic_comparisons)
        entries = self._entries(max_entries)
        used = _NO_LABELS
        if min_probability is None:
            result = index.find(min_score, limit, entries, exhaustive, budgets)
        else:
            used = index.set_labels(labels)
            result = index.find_weighted(
                float(min_probability), limit, entries, exhaustive, budgets
            )
        result["generation"] = 0 if stored is None else stored.stats()["generation"]
        return self._report(result, exhaustive, used)

    def _indexed(
        self, sources: tuple[Iterable[object] | _Table, ...], exhaustive: bool
    ) -> tuple[_univo.Index, _univo.Index | None]:
        """A temporary index of one source, or of two to link, and the stored one."""
        for name, records in zip(("left", "right"), sources, strict=False):
            try:
                _check_records(records)
            except UnivoError as error:
                if len(sources) == 2:
                    error.add_note(f"In the records of {name}.")
                raise
        with self._lock:
            index = self._new_index(exhaustive=exhaustive, temporary=True)
            stored = self._index
        budget = self._max_semantic_comparisons if self._ann and not exhaustive else None
        if len(sources) == 1:
            index.add(sources[0], budget)
        else:
            # What the semantic budget bounds is known with the second source.
            for name, records in zip(("left", "right"), sources, strict=True):
                try:
                    index.add(records, budget if name == "right" else None, name == "right")
                except UnivoError as error:
                    error.add_note(f"In the records of {name}.")
                    raise
        return index, stored

    def group(
        self,
        records: Iterable[object] | _Table,
        *,
        min_score: float = 0.8,
        max_group_size: int = 100,
        max_pairs: int = 1_000_000,
        max_entries: int | None = None,
        exhaustive: bool = False,
        min_probability: float | None = None,
        labels: Iterable[Label] = (),
    ) -> Groups:
        """Group a temporary dataset, without storing it.

        Exact groups are sound: equality after normalization is transitive.
        Conservative groups only join records whose every pair reaches
        ``min_score`` without a veto, up to ``max_group_size`` records; they
        never close a chain A-B-C into one group unless A-C qualifies too.

        With ``min_probability``, groups are proposed entities, by weights
        learned from ``records`` as in ``find``; ``min_score`` is not used.
        A pair reaching the minimum joins the groups of its records, unless
        the pairs across them are unlikely on average or one is vetoed.
        ``labels`` correct the weights, as in ``find``.
        """
        self._check_probability(min_probability)
        min_score = self._validate_options(min_score, 0, max_entries)
        for name, value in (("max_group_size", max_group_size), ("max_pairs", max_pairs)):
            if type(value) is not int or not 0 <= value <= 2**63 - 1:
                raise _univo.invalid_option(name, "an integer in [0, 2**63 - 1]")
        labels = self._labels(labels, min_probability is not None)
        index, _ = self._indexed((records,), exhaustive)
        used = index.set_labels(labels) if labels else _NO_LABELS
        raw = index.groups(
            min_score,
            self._entries(max_entries),
            exhaustive,
            max_group_size,
            max_pairs,
            (self._max_exhaustive_pairs, self._max_semantic_comparisons),
            None if min_probability is None else float(min_probability),
        )
        warnings = []
        if raw["approximate"]:
            warnings.append("HNSW approximate retrieval; pairs may be missing.")
        if raw["candidate_truncated"]:
            warnings.append("Candidate work limit reached; pairs may be missing.")
        if raw["split_pairs"]:
            warnings.append(
                f"{raw['split_pairs']} qualifying pairs link records left in different "
                "groups: "
                + (
                    "similarity is not transitive."
                    if min_probability is None
                    else "the other pairs between the groups are too unlikely, one is vetoed, "
                    "or max_group_size is reached."
                )
            )
        warnings += self._learning_warnings(raw, used)
        weights = raw.get("weights")
        return Groups(
            exact=tuple(tuple(group) for group in raw["exact"]),
            groups=tuple(
                Group(members=tuple(members), min_score=score, probability=probability)
                for members, score, probability in raw["groups"]
            ),
            processed=raw["processed"],
            qualifying_pairs=raw["qualifying_pairs"],
            split_pairs=raw["split_pairs"],
            candidates=raw["candidates"],
            config_fingerprint=self._native_schema.configuration_fingerprint(
                self._model_ref, self._model, self._ann
            ),
            search_profile="exhaustive"
            if exhaustive
            else ("approximate" if raw["approximate"] else "bounded"),
            candidate_truncated=raw["candidate_truncated"],
            warnings=tuple(warnings),
            weights=None if weights is None else Weights(**weights),
        )

    def merge(
        self,
        records: Iterable[Mapping[str, Any]],
        groups: Groups | Iterable[Group | Sequence[RecordId]],
        *,
        default: MergeRule = "most_common",
        rules: Mapping[str, MergeRule] | None = None,
        newest_by: str | None = None,
    ) -> list[MergedRecord]:
        """Propose one record for each group, with the source of each value.

        ``groups`` is what ``group`` returned for ``records``, or the groups
        you kept of it. ``rules`` says how to choose the value of a field, and
        ``default`` of the others. Nothing is changed: neither the records nor
        the Finder's index.
        """
        from univo._merge import merge

        _check_records(records)
        return merge(
            records,
            groups.groups if isinstance(groups, Groups) else groups,
            None if self._schema is None else self._schema.id_field,
            default,
            rules or {},
            newest_by,
        )

    def search(
        self,
        record: object,
        *,
        limit: int = 10,
        min_score: float = 0.8,
        max_entries: int | None = None,
        exhaustive: bool = False,
    ) -> Report:
        """Read-only search; exclude an existing query ID. Never merges data."""
        min_score = self._validate_options(min_score, limit, max_entries)
        result = self._persistent_index().search(
            record, min_score, limit, self._entries(max_entries), exhaustive
        )
        return self._report(result, exhaustive)

    @staticmethod
    def _validate_options(min_score: float, limit: int, max_entries: int | None) -> float:
        for name, value in (("limit", limit), ("max_entries", max_entries)):
            if value is not None and (type(value) is not int or not 0 <= value <= 2**32 - 1):
                raise _univo.invalid_option(name, "an integer in [0, 2**32 - 1]")

        return _univo.validate_threshold(min_score)

    @staticmethod
    def _check_probability(value: float | None) -> None:
        # NumPy numbers are read as min_score reads them.
        if value is not None and (
            isinstance(value, (bool, str)) or not hasattr(value, "__float__") or not 0 < value <= 1
        ):
            raise _univo.invalid_option("min_probability", "a number in (0, 1]")

    @staticmethod
    def _labels(labels: Iterable[Label], weighted: bool) -> list[Label]:
        if isinstance(labels, (str, bytes, Mapping)) or not isinstance(labels, Iterable):
            raise _univo.invalid_option("labels", "an iterable of (left_id, right_id, same)")
        labels = list(labels)
        if labels and not weighted:
            raise _univo.invalid_option("labels", "used with min_probability")
        return labels

    @staticmethod
    def _entries(value: int | None) -> int:
        return 2**32 - 1 if value is None else value

    @staticmethod
    def _learning_warnings(
        result: _univo.RawReport | _univo.RawGroups, labels: _LabelsUse = _NO_LABELS
    ) -> list[str]:
        """What to know about a result by learned weights; nothing by score."""
        warnings = []
        if "weights" in result and result.get("learned_from", 0) < _LEARNABLE_PAIRS:
            warnings.append(
                "Too few candidate pairs to learn weights from; probabilities are unreliable."
            )
        elif result.get("one_field") or (
            "weights" in result and len(result["weights"]["fields"]) == 1
        ):
            warnings.append(
                "The learned weights tell records that share one field, not entities: "
                "probabilities are unreliable. Add fields, or decide by min_score."
            )
        if result.get("unlike_left_out"):
            warnings.append(
                "min_probability is low enough for pairs that agree on no field, which are "
                "left out: raise it, or use exhaustive=True."
            )
        left_out, same, different = labels
        unlikely = result.get("unlikely_labels", 0)
        if left_out:
            warnings.append(
                f"Labels not used: {left_out}. A record is absent (the IDs 1 and '1' are not "
                "the same), or the two are of different partitions or vetoed."
            )
        if unlikely * 2 > same:
            warnings.append(
                f"Of {same} pairs labelled as one entity, {unlikely} look like two: check "
                "that the labels are of these records. Without id_field, IDs are positions, "
                "which change when a row is added or removed."
            )
        elif same >= _ONE_SIDED and not different:
            warnings.append(
                f"All {same} labels say one entity, which can push the weights too far: "
                "label the pairs that suggest returns, with both answers."
            )
        return warnings

    def _report(
        self, result: _univo.RawReport, exhaustive: bool, labels: _LabelsUse = _NO_LABELS
    ) -> Report:
        warnings = []
        if result["approximate"]:
            warnings.append(
                "HNSW approximate retrieval; matches may be missing even without saturation."
            )
        if result["candidate_truncated"]:
            warnings.append("Candidate work limit reached; matches may be missing.")
        if result["output_truncated"]:
            warnings.append("Output limit reached; total_matches includes omitted matches.")
        weights = result.get("weights")
        warnings += self._learning_warnings(result, labels)
        report = Report(
            weights=None if weights is None else Weights(**weights),
            matches=(),
            processed=result["processed"],
            total_matches=result["total_matches"],
            candidates=result["candidates"],
            generation=result["generation"],
            config_fingerprint=self._native_schema.configuration_fingerprint(
                self._model_ref, self._model, self._ann
            ),
            search_profile="exhaustive"
            if exhaustive
            else ("approximate" if result["approximate"] else "bounded"),
            candidate_truncated=result["candidate_truncated"],
            output_truncated=result["output_truncated"],
            warnings=tuple(warnings),
        )
        # Not made before they are read: many matches take seconds and gigabytes.
        del report.__dict__["matches"]
        report.__dict__["_found"] = result["matches"]
        return report

    @staticmethod
    def _snapshot_budget(value: int) -> None:
        if type(value) is not int or not 0 < value <= 2**63 - 1:
            raise _univo.invalid_option("max_snapshot_bytes", "an integer in [1, 2**63 - 1]")

    def save(self, path: str | os.PathLike[str], *, max_snapshot_bytes: int = 512 << 20) -> None:
        """Publish a complete local snapshot; concurrent writers are refused."""
        import json
        from dataclasses import asdict

        self._snapshot_budget(max_snapshot_bytes)
        # Reject giant schema/reference strings before JSON copies or model I/O.
        metadata_chars = len(self._model_ref)
        if self._schema is not None:
            metadata_chars += 128 * len(self._schema.fields)
            for field_path in self._schema.fields:
                metadata_chars += len(field_path)
            metadata_chars += sum(len(path) for path in self._schema.partition_by)
            metadata_chars += len(self._schema.id_field or "")
        if metadata_chars > 1 << 20:
            raise _univo.invalid_option(
                "snapshot_metadata", "shorter field paths and model references"
            )
        index = self._persistent_index()
        with self._lock:
            schema = None
            if self._schema is not None:
                schema = {
                    "fields": [
                        {
                            "path": path,
                            "kind": "text" if isinstance(options, Text) else "exact",
                            "options": asdict(options),
                        }
                        for path, options in self._schema.fields.items()
                    ],
                    "id_field": self._schema.id_field,
                    "partition_by": list(self._schema.partition_by),
                    "max_fields": self._schema.max_fields,
                    "max_depth": self._schema.max_depth,
                    "max_selected_bytes": self._schema.max_selected_bytes,
                }
            resolved = None
            if self._model is not None:
                resolved = (
                    f"{self._model.repository}@{self._model.revision}"
                    if self._model.repository is not None
                    else os.fspath(self._model.path)
                )
            config = {
                "schema": schema,
                "model": self._model_ref,
                "resolved_model": resolved,
                "max_records": self._max_records,
                "max_exhaustive_pairs": self._max_exhaustive_pairs,
                "max_semantic_comparisons": self._max_semantic_comparisons,
                "embedding_cache_bytes": self._embedding_cache_bytes,
            }
            if self._ann is not None:
                config.update(
                    retrieval=self._retrieval,
                    ann_ef_search=self._ann_ef_search,
                    ann_max_candidates=self._ann_max_candidates,
                )
        index.save(os.fspath(path), json.dumps(config, allow_nan=False), max_snapshot_bytes)

    @classmethod
    def load(
        cls,
        path: str | os.PathLike[str],
        *,
        offline: bool = False,
        cache_dir: str | os.PathLike[str] | None = None,
        hub_url: str | None = None,
        threads: int | None = None,
        max_snapshot_bytes: int = 512 << 20,
        max_records: int = 100_000,
    ) -> Finder:
        """Restore selected fields and vectors; verify the pinned local model.

        Semantic snapshots require compatible model files, cached when offline.
        This explicit call may load a model. It never reencodes saved records.
        """
        import json

        cls._snapshot_budget(max_snapshot_bytes)
        if type(max_records) is not int or not 0 < max_records <= 2**32 - 1:
            raise _univo.invalid_option("max_records", "an integer in [1, 2**32 - 1]")
        snapshot = _univo.Snapshot(os.fspath(path), max_snapshot_bytes)
        config = json.loads(snapshot.configuration)
        try:
            saved_schema = config.pop("schema")
            resolved = config.pop("resolved_model")
            schema = None
            if saved_schema is not None:
                fields = {}
                for item in saved_schema.pop("fields"):
                    kind = item["kind"]
                    if kind not in ("text", "exact") or item["path"] in fields:
                        raise ValueError("invalid fields")
                    fields[item["path"]] = (Text if kind == "text" else Exact)(**item["options"])
                schema = Schema(fields=fields, **saved_schema)
            finder = cls(
                schema=schema,
                offline=offline,
                cache_dir=cache_dir,
                hub_url=hub_url,
                threads=threads,
                **config,
            )
            if resolved is not None and not isinstance(resolved, str):
                raise ValueError("invalid model reference")
            finder._max_records = min(finder._max_records, max_records)
            finder._resolved_ref = resolved
        except (KeyError, TypeError, ValueError, AttributeError):
            raise _univo.invalid_option("snapshot", "a supported Finder configuration") from None
        if finder._native_schema.needs_model and resolved is None:
            raise _univo.invalid_option("snapshot", "a pinned semantic model")
        snapshot.check_capacity(finder._max_records)
        finder._resolve_model()
        finder._index = snapshot.restore(
            finder._native_schema,
            finder._max_records,
            finder._model,
            finder._worker_pool(),
            finder._embedding_cache,
            finder._ann,
        )
        return finder

    def config(self) -> dict[str, object]:
        """Resolved schema and versions; model revision appears after lazy loading."""
        from dataclasses import asdict

        with self._lock:
            return {
                "policy": "generic-v1",
                "scoring_version": _univo.SCORING_VERSION,
                "search_version": _univo.SEARCH_VERSION,
                "normalizer_version": _univo.NORMALIZER_VERSION,
                "fields": {"<record>": asdict(Text())}
                if self._schema is None
                else {path: asdict(options) for path, options in self._schema.fields.items()},
                "id_field": None if self._schema is None else self._schema.id_field,
                "partition_by": () if self._schema is None else self._schema.partition_by,
                "model": self._model_ref,
                "model_loaded": self._model is not None,
                "resolved_model": None if self._model is None else self._model.name,
                "offline": self._offline,
                "threads": self._threads,
                "max_records": self._max_records,
                "max_exhaustive_pairs": self._max_exhaustive_pairs,
                "max_semantic_comparisons": self._max_semantic_comparisons,
                "embedding_cache_bytes": self._embedding_cache_bytes,
                "retrieval": self._retrieval,
                "ann_ef_search": self._ann_ef_search,
                "ann_max_candidates": self._ann_max_candidates,
                "config_fingerprint": self._native_schema.configuration_fingerprint(
                    self._model_ref, self._model, self._ann
                ),
            }

    def stats(self) -> dict[str, int]:
        """Index counts and separate cache diagnostics; byte values are estimates."""
        with self._lock:
            index, cache = self._index, self._embedding_cache
        stats = (
            {
                "records": 0,
                "retained_slots": 0,
                "tombstones": 0,
                "generation": 0,
                "index_bytes": 0,
                "ann_bytes": 0,
                "ann_nodes": 0,
            }
            if index is None
            else index.stats()
        )
        stats.update(
            cache.stats()
            if cache is not None
            else {
                "embedding_cache_hits": 0,
                "embedding_cache_misses": 0,
                "embedding_cache_evictions": 0,
                "embedding_cache_bytes": 0,
                "embedding_cache_entries": 0,
            }
        )
        return stats
