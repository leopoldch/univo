import os
from collections.abc import Callable, Iterable
from pathlib import Path
from typing import Literal, NotRequired, Protocol, TypedDict, TypeVar

_Match = TypeVar("_Match")

__version__: str
ERROR_KINDS: list[str]
SCORING_VERSION: int
SEARCH_VERSION: int
NORMALIZER_VERSION: int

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

class Matches:
    def __len__(self) -> int: ...
    def build(self, match: Callable[..., _Match]) -> tuple[_Match, ...]: ...
    def stream(self) -> object: ...

class RawWeights(TypedDict):
    prior: float
    fields: dict[str, dict[str, float]]

class RawReport(TypedDict):
    weights: NotRequired[RawWeights]
    learned_from: NotRequired[int]
    one_field: NotRequired[bool]
    unlikely_labels: NotRequired[int]
    unlike_left_out: NotRequired[bool]
    matches: Matches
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
    groups: list[tuple[list[str | int], float, float | None]]
    processed: int
    qualifying_pairs: int
    split_pairs: int
    candidates: int
    candidate_truncated: bool
    approximate: bool
    weights: NotRequired[RawWeights]
    learned_from: NotRequired[int]
    one_field: NotRequired[bool]
    unlikely_labels: NotRequired[int]
    unlike_left_out: NotRequired[bool]

class Index:
    def __init__(
        self,
        schema: Schema,
        max_records: int,
        model: Model | None = None,
        pool: WorkerPool | None = None,
        cache: EmbeddingCache | None = None,
        ann: tuple[int, int] | None = None,
        temporary: bool = False,
    ) -> None: ...
    def add(
        self, inputs: object, semantic_budget: int | None = None, second: bool = False
    ) -> list[str | int]: ...
    def upsert(self, inputs: object) -> list[str | int]: ...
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
    def set_labels(
        self, inputs: Iterable[tuple[str | int, str | int, bool]]
    ) -> tuple[int, int, int]: ...
    def suggest(self, limit: int, max_semantic_comparisons: int) -> RawReport: ...
    def groups(
        self,
        min_score: float,
        max_entries: int,
        exhaustive: bool,
        max_group_size: int,
        max_pairs: int,
        budgets: tuple[int, int],
        min_probability: float | None,
    ) -> RawGroups: ...
    def save(self, path: str, configuration: str, max_bytes: int) -> None: ...
    def stats(self) -> dict[str, int]: ...

class WorkerPool:
    def __init__(self, threads: int) -> None: ...
    @property
    def threads(self) -> int: ...
    @property
    def started(self) -> bool: ...

def available_threads() -> int: ...
def suggest_fields(
    inputs: object,
) -> list[tuple[str, Literal["id", "text", "exact", "left_out"], str]]: ...
def central_text(texts: list[str], counts: list[int]) -> int: ...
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
