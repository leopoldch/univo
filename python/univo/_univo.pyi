import os
from collections.abc import Iterable
from pathlib import Path
from typing import Literal, NotRequired, Protocol, TypedDict

__version__: str
ERROR_KINDS: list[str]
SCORING_VERSION: int
SEARCH_VERSION: int
NORMALIZER_VERSION: int
WEIGHTS_VERSION: int

class Transport(Protocol):
    def fetch(self, url: str, destination: os.PathLike[str], max_bytes: int) -> None: ...
    def fetch_text(self, url: str, max_bytes: int) -> str: ...
    def keep_waiting(self) -> bool: ...

class Model:
    @property
    def name(self) -> str: ...
    @property
    def source(self) -> str: ...
    @property
    def repository(self) -> str | None: ...
    @property
    def revision(self) -> str | None: ...
    @property
    def path(self) -> Path: ...
    @property
    def dimension(self) -> int: ...
    @property
    def backend(self) -> str: ...
    @property
    def files(self) -> list[tuple[str, int, str]]: ...
    def encode(self, texts: list[str]) -> tuple[bytes, list[int]]: ...

def load_model(
    model: str,
    *,
    transport: Transport,
    hub_url: str | None = None,
    offline: bool = False,
    cache_dir: str | None = None,
) -> Model: ...

FieldSpec = tuple[str, str, str, float, bool, bool, str]

class Schema:
    def __init__(
        self,
        fields: list[FieldSpec] | None = None,
        id_field: str | None = None,
        partition_by: list[str] = ...,
        limits: tuple[int, int, int] = ...,
    ) -> None: ...
    @property
    def needs_model(self) -> bool: ...
    def check_mutation(self, operation: str) -> None: ...
    def missing_ids(self, inputs: Iterable[str | int], max: int) -> list[str | int]: ...
    def configuration_fingerprint(
        self, model_ref: str, model: Model | None = None, ann: tuple[int, int] | None = None
    ) -> str: ...

class RawMatch(TypedDict):
    left_id: str | int
    right_id: str | int
    score: float
    kind: Literal["exact", "candidate"]
    field_scores: dict[str, float | None]
    reasons: list[str]
    conflicts: list[str]
    coverage: float
    probability: NotRequired[float]
    weight: NotRequired[float]
    field_weights: NotRequired[dict[str, float | None]]

class RawWeights(TypedDict):
    prior: float
    fields: dict[str, dict[str, float]]

class RawFit(TypedDict):
    weights: RawWeights
    learned_from: int
    fitted_records: int
    fitted_generation: int

class RawReport(TypedDict):
    weights: NotRequired[RawWeights]
    learned_from: NotRequired[int]
    fitted_records: NotRequired[int]
    fitted_generation: NotRequired[int]
    outgrown: NotRequired[bool]
    matches: list[RawMatch]
    processed: int
    total_matches: int
    candidates: int
    generation: int
    approximate: bool
    candidate_truncated: bool
    output_truncated: bool

class RawDecision(TypedDict):
    decision: Literal["inserted", "matched", "review"]
    id: str | int | None
    report: RawReport

class RawGroups(TypedDict):
    exact: list[list[str | int]]
    groups: list[tuple[list[str | int], float]]
    processed: int
    qualifying_pairs: int
    split_pairs: int
    candidates: int
    candidate_truncated: bool
    approximate: bool

class RawEntities(TypedDict):
    entities: list[tuple[list[str | int], float, float]]
    split: list[RawMatch]
    processed: int
    qualifying_pairs: int
    split_pairs: int
    candidates: int
    candidate_truncated: bool
    approximate: bool
    weights: RawWeights
    learned_from: int

class Index:
    def __init__(
        self,
        schema: Schema,
        max_records: int,
        model: Model | None = None,
        pool: WorkerPool | None = None,
        cache: EmbeddingCache | None = None,
        ann: tuple[int, int] | None = None,
    ) -> None: ...
    def add(
        self, inputs: Iterable[object], semantic_budget: int | None = None
    ) -> list[str | int]: ...
    def upsert(self, inputs: Iterable[object]) -> list[str | int]: ...
    def remove(self, inputs: Iterable[str | int]) -> list[str | int]: ...
    def search(
        self, input: object, min_score: float, limit: int, max_entries: int, exhaustive: bool
    ) -> RawReport: ...
    def check_or_add(
        self, input: object, min_score: float, limit: int, max_entries: int, exhaustive: bool
    ) -> RawDecision: ...
    def find(
        self,
        min_score: float,
        limit: int,
        max_entries: int,
        exhaustive: bool,
        budgets: tuple[int, int],
    ) -> RawReport: ...
    def find_weighted(
        self,
        min_probability: float,
        limit: int,
        max_entries: int,
        exhaustive: bool,
        budgets: tuple[int, int],
    ) -> RawReport: ...
    def groups(
        self,
        min_score: float,
        max_entries: int,
        exhaustive: bool,
        max_group_size: int,
        max_pairs: int,
        budgets: tuple[int, int],
    ) -> RawGroups: ...
    def entities(
        self,
        min_probability: float,
        min_completeness: float,
        limit: int,
        max_entries: int,
        exhaustive: bool,
        max_entity_size: int,
        max_pairs: int,
        budgets: tuple[int, int],
    ) -> RawEntities: ...
    def save(self, path: str, configuration: str, max_bytes: int) -> None: ...
    def stats(self) -> dict[str, int]: ...
    def fit(self) -> RawFit: ...
    def search_weighted(
        self, input: object, min_probability: float, limit: int, max_entries: int, exhaustive: bool
    ) -> RawReport: ...
    def check_or_add_weighted(
        self, input: object, min_probability: float, limit: int, max_entries: int, exhaustive: bool
    ) -> RawDecision: ...

class WorkerPool:
    def __init__(self, threads: int) -> None: ...
    @property
    def threads(self) -> int: ...
    @property
    def started(self) -> bool: ...

def available_threads() -> int: ...
def validate_model(model: str) -> None: ...
def invalid_option(name: str, expected: str) -> Exception: ...
def validate_threshold(min_score: float) -> float: ...

class EmbeddingCache:
    def __init__(self, model: Model, max_bytes: int) -> None: ...
    def stats(self) -> dict[str, int]: ...

class Snapshot:
    def __init__(self, path: str, max_bytes: int) -> None: ...
    @property
    def configuration(self) -> str: ...
    def check_capacity(self, max_records: int) -> None: ...
    def restore(
        self,
        schema: Schema,
        max_records: int,
        model: Model | None = None,
        pool: WorkerPool | None = None,
        cache: EmbeddingCache | None = None,
        ann: tuple[int, int] | None = None,
    ) -> Index: ...
